//! The client of the control API: what `send`, `capture`, `wait`, `run`,
//! `watch`, `commands` and `token` share, and what the MCP server
//! (`mcp/`) uses to drive panes through the daemon.
//!
//! - [`CallPort`]: one connection after the hello, on which calls are sent
//!   without waiting and messages received as they come. [`LiveCalls`] is
//!   the real one over `session-client`; tests script their own.
//! - [`open`]: resolves the session, opens a control attachment with
//!   `ControlOpen` asking for exactly the rights given, and returns an
//!   [`Attachment`] with what `ControlOpened` said.
//! - [`Attachment::call`] (and [`Caller`], which the MCP server's shared
//!   attachments implement too): sends one call with a fresh number and
//!   waits for the answer that repeats it. Answers of other calls are skipped; event
//!   notices go to the caller's hook; `Bye` ends the attachment. Ctrl+C
//!   (the interrupt flag) sends `CallCancel` once: a write that waits for a
//!   person is withdrawn, one already written answers as it would have.
//! - [`CtlError`]: every way a command can fail, with its exit status
//!   (session-control 9.4) and its name in a `--json` error object.
//!
//! Everything a pane gives back is terminal output, which a program in the
//! pane controls. [`safe_text`] makes it harmless for a terminal: no
//! control character and no invisible or direction-changing character is
//! printed as it is. [`json_text`] does the same for JSON, where such text
//! is listed by path in `untrusted`.
//!
//! This client never widens: it asks for the rights its command needs and
//! no more, never repeats a refused write, never answers a prompt and never
//! turns a refusal into another call.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crabitty_core::launch::control::Target;
use crabitty_core::launch::exit_code;
use crabitty_session_client::{ClientError, Connection};
use crabitty_session_proto::command::Refusal;
use crabitty_session_proto::control::Rights;
use crabitty_session_proto::features;
use crabitty_session_proto::ids::{PaneId, SessionId};
use crabitty_session_proto::layout::LayoutDoc;
use crabitty_session_proto::msg::{ByeReason, ControlMsg, ErrorCode, SessionTarget};
use crabitty_session_proto::text::{MESSAGE_MAX, sanitize};
use crabitty_session_proto::token::TokenValue;

use super::port::{Connector, exit_for, message_for};
pub(crate) use super::target::{PanePos, resolve_pane, walk};

/// The features a control command offers in its hello.
pub(crate) const CALL_FEATURES: u64 = features::CONTROL | features::COMMANDS | features::ZSTD;

/// The keychain service of the caller's tokens: `<APP_ID>.control`.
pub(crate) fn keychain_service() -> String {
    format!("{}.control", crabitty_brand::APP_ID)
}

/// How long an in-order request (the session list, the open) waits.
pub(crate) const REQUEST_WAIT: Duration = Duration::from_secs(30);
/// A keep-alive goes out after this long without sending.
pub(crate) const PING_AFTER: Duration = Duration::from_secs(5);
/// How often a waiting call looks at the interrupt flag.
pub(crate) const POLL: Duration = Duration::from_millis(100);
/// After `CallCancel`, how long the answer is waited for.
pub(crate) const CANCEL_WAIT: Duration = Duration::from_secs(5);

// ------------------------------------------------------------ the port

/// One connection to a daemon after the hello.
pub(crate) trait CallPort: Send {
    /// Sends a message without waiting.
    fn send(&mut self, m: ControlMsg) -> Result<(), ClientError>;
    /// The next message until `deadline`; `None` when none came.
    fn next(&mut self, deadline: Instant) -> Result<Option<ControlMsg>, ClientError>;
    /// The features both sides agreed on.
    fn features(&self) -> u64;
    /// The daemon's epoch from its hello.
    fn daemon_epoch(&self) -> u64;
}

/// The live port.
pub(crate) struct LiveCalls(Connection);

impl LiveCalls {
    pub(crate) fn new(c: Connection) -> Self {
        Self(c)
    }
}

impl CallPort for LiveCalls {
    fn send(&mut self, m: ControlMsg) -> Result<(), ClientError> {
        self.0.send_call(m)
    }

    fn next(&mut self, deadline: Instant) -> Result<Option<ControlMsg>, ClientError> {
        self.0.next_control(deadline)
    }

    fn features(&self) -> u64 {
        self.0.server().features
    }

    fn daemon_epoch(&self) -> u64 {
        self.0.server().daemon_epoch
    }
}

// ------------------------------------------------------------ errors

/// Why a control command failed.
#[derive(Debug)]
pub(crate) enum CtlError {
    /// Reaching the daemon failed (spec 8.4's statuses).
    Client(ClientError),
    /// The daemon refused a call (`CallError`).
    Refused {
        /// For programs.
        name: Refusal,
        /// The daemon's sentence.
        message: String,
    },
    /// The daemon refused an in-order request (`Error`): the open, a token
    /// request.
    Daemon {
        /// Its code.
        code: ErrorCode,
        /// The daemon's sentence.
        message: String,
    },
    /// The daemon closed the control attachment.
    Closed(ByeReason),
    /// The daemon lacks the control calls.
    Version,
    /// No such session, tab or pane.
    NotFound(String),
    /// A usage error found after the words parsed (standard input).
    Usage(String),
    /// The keychain could not give or keep a token.
    Keychain(String),
    /// Anything else, said in a sentence.
    Failed(String),
    /// Ctrl+C withdrew the call.
    Cancelled,
}

impl From<ClientError> for CtlError {
    fn from(e: ClientError) -> Self {
        Self::Client(e)
    }
}

/// The exit status of a refusal (session-control 9.4).
pub(crate) fn refusal_exit(r: Refusal) -> u8 {
    use Refusal as R;
    match r {
        R::Invalid | R::TooLarge => exit_code::USAGE,
        R::NotFound => exit_code::NO_SESSION,
        R::Unsupported => exit_code::VERSION,
        R::Forbidden
        | R::Limit
        | R::Limited
        | R::Busy
        | R::NotAtPrompt
        | R::LineNotEmpty
        | R::AltScreen
        | R::NoIntegration => exit_code::REFUSED,
        R::Cancelled => CANCELLED,
        R::Failed | R::Gap | R::PaneExited | R::NotStarted => exit_code::FAILURE,
    }
}

/// The exit status after Ctrl+C withdrew a call (128 + SIGINT, as a shell
/// reports a command it interrupted).
pub(crate) const CANCELLED: u8 = 130;

fn code_exit(c: ErrorCode) -> u8 {
    match c {
        ErrorCode::NotFound => exit_code::NO_SESSION,
        ErrorCode::Forbidden | ErrorCode::Limit | ErrorCode::Limited | ErrorCode::Timeout => {
            exit_code::REFUSED
        }
        ErrorCode::Invalid => exit_code::USAGE,
        ErrorCode::Unsupported => exit_code::VERSION,
        ErrorCode::Protocol | ErrorCode::Exists | ErrorCode::Failed => exit_code::FAILURE,
    }
}

fn code_name(c: ErrorCode) -> &'static str {
    match c {
        ErrorCode::NotFound => "not_found",
        ErrorCode::Forbidden => "forbidden",
        ErrorCode::Limit => "limit",
        ErrorCode::Limited => "limited",
        ErrorCode::Timeout => "timeout",
        ErrorCode::Invalid => "invalid",
        ErrorCode::Unsupported => "unsupported",
        ErrorCode::Exists => "exists",
        ErrorCode::Protocol | ErrorCode::Failed => "failed",
    }
}

impl CtlError {
    /// The exit status (session-control 9.4).
    pub(crate) fn exit(&self) -> u8 {
        match self {
            Self::Client(e) => exit_for(e),
            Self::Refused { name, .. } => refusal_exit(*name),
            Self::Daemon { code, .. } => code_exit(*code),
            Self::Closed(ByeReason::Kicked) => exit_code::REFUSED,
            Self::Closed(_) | Self::Keychain(_) | Self::Failed(_) => exit_code::FAILURE,
            Self::Version => exit_code::VERSION,
            Self::NotFound(_) => exit_code::NO_SESSION,
            Self::Usage(_) => exit_code::USAGE,
            Self::Cancelled => CANCELLED,
        }
    }

    /// The name in a `--json` error object: the daemon's refusal names
    /// unchanged, and a few of this command's own.
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::Client(e) => match exit_for(e) {
                exit_code::NOT_RUNNING => "not_running",
                exit_code::VERSION => "version",
                exit_code::TRANSPORT => "transport",
                exit_code::USAGE => "usage",
                _ => "failed",
            },
            Self::Refused { name, .. } => name.name(),
            Self::Daemon { code, .. } => code_name(*code),
            Self::Closed(_) => "closed",
            Self::Version => "unsupported",
            Self::NotFound(_) => "not_found",
            Self::Usage(_) => "usage",
            Self::Keychain(_) => "keychain",
            Self::Failed(_) => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// The sentence for a person. The daemon's own sentences are passed
    /// on as they are, cleaned of anything a terminal would act on.
    pub(crate) fn message(&self) -> String {
        match self {
            Self::Client(e) => message_for(e),
            Self::Refused { message, .. } | Self::Daemon { message, .. } => {
                sanitize(message, MESSAGE_MAX)
            }
            Self::Closed(r) => match r {
                // The farewell names no cause: someone at the session
                // disconnected the program, its token ended or was revoked,
                // control was turned off, or its account was taken off the
                // list, lowered or narrowed. The user documents list them.
                ByeReason::Kicked => {
                    "the background session service disconnected this program from the session"
                        .into()
                }
                ByeReason::SessionEnded => "the session ended".into(),
                ByeReason::ServerExit | ByeReason::Upgrade => {
                    "the background session service stopped".into()
                }
                _ => "the background session service closed the connection".into(),
            },
            Self::Version => "the background session service cannot serve this command: it is \
                 older than this command (update it, then restart it)"
                .into(),
            Self::NotFound(m) | Self::Usage(m) | Self::Keychain(m) | Self::Failed(m) => m.clone(),
            Self::Cancelled => "cancelled; nothing that was still waiting was written".into(),
        }
    }
}

// ------------------------------------------------------------ text

/// Characters that draw nothing, join or split what is around them, or
/// turn the direction of text around: never printed as themselves.
fn invisible(c: char) -> bool {
    matches!(c as u32,
        0x00AD
        | 0x034F
        | 0x061C
        | 0x115F | 0x1160
        | 0x17B4 | 0x17B5
        | 0x180B..=0x180F
        | 0x200B..=0x200F
        | 0x2028..=0x202E
        | 0x205F..=0x206F
        | 0x3164
        | 0xFE00..=0xFE0F
        | 0xFEFF
        | 0xFFA0
        | 0xFFF0..=0xFFFB
        | 0x1D173..=0x1D17A
        | 0xE0000..=0xE0FFF
    )
}

/// Terminal text made harmless for the caller's terminal: printable text
/// and tabs as they are; every other control character (C0, DEL, C1) as
/// `\xNN` or `\u{NN}`, and invisible or direction-changing characters as
/// `\u{...}`. A line feed is kept only when `lines` is true. The result
/// holds no escape sequence.
pub(crate) fn safe_text(s: &str, lines: bool) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\t' => out.push('\t'),
            '\n' if lines => out.push('\n'),
            c if (c as u32) < 0x20 || c as u32 == 0x7F => {
                let _ = write!(out, "\\x{:02x}", c as u32);
            }
            c if (0x80..0xA0).contains(&(c as u32)) || invisible(c) => {
                let _ = write!(out, "\\u{{{:x}}}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

/// JSON text that is also harmless on a terminal: the serialised `v`, with
/// DEL, C1 controls and invisible or direction-changing characters
/// written as `\u` escapes (JSON already escapes C0). The value is the
/// same for a JSON reader.
pub(crate) fn json_text(v: &serde_json::Value) -> String {
    use std::fmt::Write as _;
    let s = v.to_string();
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        let n = c as u32;
        if n == 0x7F || (0x80..0xA0).contains(&n) || invisible(c) {
            let mut buf = [0u16; 2];
            for unit in c.encode_utf16(&mut buf) {
                let _ = write!(out, "\\u{unit:04x}");
            }
        } else {
            out.push(c);
        }
    }
    out
}

// ------------------------------------------------------------ opening

/// What a command needs from its process to reach the right daemon and
/// pane.
pub(crate) struct Place<'a> {
    /// `<P>_SESSION` of this process, parsed.
    pub inside: Option<&'a crabitty_core::env::SessionEnv>,
    /// `<P>_PANE` of this process.
    pub pane: Option<u64>,
}

/// A control attachment, open.
pub(crate) struct Attachment {
    port: Box<dyn CallPort>,
    next_call: u32,
    last_sent: Instant,
    nonce: u64,
    /// The attachment's id.
    pub control: u64,
    /// The session.
    pub session: SessionId,
    /// The session's name, as the daemon sent it.
    pub name: String,
    /// The rights granted.
    pub rights: Rights,
    /// The layout when it opened.
    pub layout: LayoutDoc,
    /// The pane the target named.
    pub pane: PaneId,
}

/// What a call does while it waits.
#[derive(Default)]
pub(crate) struct Hooks<'a> {
    /// Ctrl+C: the call is withdrawn with `CallCancel` once.
    pub interrupt: Option<&'a AtomicBool>,
    /// Every message that is not the answer (event notices).
    pub other: Option<&'a mut dyn FnMut(ControlMsg)>,
}

/// Waits for the in-order answer `want` accepts on `port`; `Error` and
/// `Bye` end it, and so does Ctrl+C when `interrupt` is given (the caller
/// then drops the connection, which withdraws what the daemon still
/// holds for it).
pub(crate) fn request(
    port: &mut dyn CallPort,
    m: ControlMsg,
    wait: Duration,
    want: fn(&ControlMsg) -> bool,
    interrupt: Option<&AtomicBool>,
) -> Result<ControlMsg, CtlError> {
    port.send(m)?;
    let deadline = Instant::now() + wait;
    loop {
        let step = (Instant::now() + POLL).min(deadline);
        match port.next(step)? {
            None => {
                if interrupt.is_some_and(|f| f.load(Ordering::Acquire)) {
                    return Err(CtlError::Cancelled);
                }
                if Instant::now() >= deadline {
                    return Err(CtlError::Client(ClientError::Timeout));
                }
            }
            Some(m) if want(&m) => return Ok(m),
            Some(ControlMsg::Error { code, message, .. }) => {
                return Err(CtlError::Daemon { code, message });
            }
            Some(ControlMsg::Bye { reason }) => return Err(CtlError::Closed(reason)),
            Some(_) => {}
        }
    }
}

/// The token's value: read from the keychain or from standard input.
/// Never printed; the caller hands it to [`open`], which moves it into the
/// message that the writer overwrites once it was encoded.
pub(crate) fn token_value(
    source: Option<&crabitty_core::launch::control::TokenSource>,
    keychain: &dyn crabitty_keychain::Keychain,
    stdin: &mut dyn std::io::Read,
) -> Result<Option<TokenValue>, CtlError> {
    use crabitty_core::launch::control::TokenSource;
    use zeroize::Zeroizing;
    let Some(source) = source else {
        return Ok(None);
    };
    let text: Zeroizing<String> = match source {
        TokenSource::Keychain(name) => match keychain.get(&keychain_service(), name) {
            Ok(Some(v)) => Zeroizing::new(v),
            Ok(None) => {
                return Err(CtlError::Keychain(format!(
                    "the keychain has no token named {name}"
                )));
            }
            Err(e) => return Err(CtlError::Keychain(keychain_unusable(&e))),
        },
        TokenSource::Stdin => {
            // One line: at most a little more than a token's text.
            let mut buf = Zeroizing::new(Vec::with_capacity(160));
            let mut byte = [0u8; 1];
            loop {
                match stdin.read(&mut byte) {
                    Ok(0) => break,
                    Ok(_) if byte[0] == b'\n' => break,
                    Ok(_) => {
                        if buf.len() >= 256 {
                            return Err(CtlError::Usage(
                                "--token-stdin: the line is not a token".into(),
                            ));
                        }
                        buf.push(byte[0]);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => {
                        return Err(CtlError::Failed("cannot read standard input".into()));
                    }
                }
            }
            Zeroizing::new(String::from_utf8_lossy(&buf).into_owned())
        }
    };
    match TokenValue::parse_line(&text) {
        Some(v) => Ok(Some(v)),
        None => Err(match source {
            TokenSource::Keychain(name) => {
                CtlError::Keychain(format!("the keychain's entry {name} is not a token"))
            }
            TokenSource::Stdin => CtlError::Usage("--token-stdin: the line is not a token".into()),
        }),
    }
}

/// The sentence for a keychain that cannot be used.
pub(crate) fn keychain_unusable(e: &crabitty_keychain::KeychainError) -> String {
    use crabitty_keychain::KeychainError as K;
    match e {
        K::Unavailable(_) => {
            "no keychain is available here; use --token-stdin, and token mint --print to see a \
             new token once"
                .into()
        }
        K::Cancelled | K::Locked(_) => {
            "the keychain is locked; unlock it and try again, or use --token-stdin".into()
        }
        other => sanitize(&format!("the keychain failed: {other}"), MESSAGE_MAX),
    }
}

/// Opens a control attachment for `target` with exactly `want`: the
/// session list for a name or the default session, then `ControlOpen`
/// with `token`, then the pane `target` names in the layout.
pub(crate) fn open(
    c: &dyn Connector,
    place: &Place<'_>,
    target: Option<&Target>,
    token: Option<TokenValue>,
    want: Rights,
    label: &str,
    extra_features: u64,
) -> Result<Attachment, CtlError> {
    // The default session: the one this process runs in, on its daemon.
    let default = target.is_none_or(|t| t.session.is_none());
    let inside = place.inside.filter(|_| default);
    let endpoint: Option<PathBuf> = inside.map(|i| i.socket.clone());
    // An id alone (`%ID`, `@ID`) is looked for in every session, which
    // needs the tree of the sessions.
    let bare = target.is_some_and(super::target::is_bare_id);
    let tree_features = features::OVERVIEW | features::AUTOMATION;
    let asked = CALL_FEATURES | extra_features | if bare { tree_features } else { 0 };
    let mut port = c.calls(endpoint.as_deref(), asked)?;
    let need = features::CONTROL | features::COMMANDS;
    if port.features() & need != need {
        return Err(CtlError::Version);
    }
    // A session variable of another daemon life names nothing here.
    let inside = inside.filter(|i| i.epoch == port.daemon_epoch());
    // The session that has the id, among the sessions the service lists
    // for this connection. A service without the commands of programs that
    // drive sessions keeps the old way: the default session.
    let by_id = match target {
        Some(t) if bare && port.features() & tree_features == tree_features => {
            let tree = session_tree(port.as_mut())?;
            super::target::session_of_id(&tree, t).transpose()?
        }
        _ => None,
    };
    let session = match (by_id, inside, target.and_then(|t| t.session.as_deref())) {
        (Some(id), _, _) => SessionTarget::Id(id),
        (None, Some(i), _) => SessionTarget::Id(SessionId(i.session)),
        (None, None, name) => {
            let list = list_sessions(port.as_mut())?;
            match crabitty_core::launch::resolve_target(name, &list, false) {
                Ok(id) => SessionTarget::Id(id),
                Err(e) => {
                    return Err(CtlError::NotFound(match name {
                        None => "there is no session".into(),
                        Some(_) => sanitize(&e.to_string(), MESSAGE_MAX),
                    }));
                }
            }
        }
    };
    let opened = request(
        port.as_mut(),
        ControlMsg::ControlOpen {
            session,
            token,
            want,
            label: label
                .chars()
                .take(crabitty_session_proto::control::LABEL_MAX)
                .collect(),
        },
        REQUEST_WAIT,
        |m| matches!(m, ControlMsg::ControlOpened { .. }),
        None,
    )?;
    let ControlMsg::ControlOpened {
        control,
        session,
        name,
        rights,
        layout,
    } = opened
    else {
        unreachable!("accepted above")
    };
    let here = place.pane.map(PaneId).filter(|_| inside.is_some());
    let pane = resolve_pane(&layout, target, here)?;
    Ok(Attachment {
        port,
        next_call: 1,
        last_sent: Instant::now(),
        nonce: 0,
        control,
        session,
        name: sanitize(&name, 69),
        rights,
        layout,
        pane,
    })
}

/// The live sessions with their tabs and panes, as `TreeRequest` answers
/// them on `port` (within this connection's scope).
fn session_tree(
    port: &mut dyn CallPort,
) -> Result<Vec<crabitty_session_proto::overview::TreeSession>, CtlError> {
    match request(
        port,
        ControlMsg::TreeRequest { dormant: false },
        REQUEST_WAIT,
        |m| matches!(m, ControlMsg::SessionTree { .. }),
        None,
    )? {
        ControlMsg::SessionTree { sessions, .. } => Ok(sessions),
        _ => unreachable!("accepted above"),
    }
}

/// The live sessions, as `ListSessions` answers them on `port`.
pub(crate) fn list_sessions(
    port: &mut dyn CallPort,
) -> Result<Vec<crabitty_session_proto::msg::SessionInfo>, CtlError> {
    match request(
        port,
        ControlMsg::ListSessions { dormant: false },
        REQUEST_WAIT,
        |m| matches!(m, ControlMsg::SessionList { .. }),
        None,
    )? {
        ControlMsg::SessionList { sessions } => Ok(sessions),
        _ => unreachable!("accepted above"),
    }
}

/// The call number an answer repeats, for the answers of calls.
pub(crate) fn answer_of(m: &ControlMsg) -> Option<u32> {
    use ControlMsg as C;
    match m {
        C::PaneSent { call, .. }
        | C::PaneCaptured { call, .. }
        | C::PaneRows { call, .. }
        | C::PaneWaited { call, .. }
        | C::PaneRan { call, .. }
        | C::CommandsReply { call, .. }
        | C::PaneCaptured2 { call, .. }
        | C::PaneInputDone { call, .. }
        | C::CallError { call, .. } => Some(*call),
        _ => None,
    }
}

impl Attachment {
    /// Sends the call `make` builds with a fresh number, and waits for its
    /// answer (`CallError` is [`CtlError::Refused`]).
    pub(crate) fn call(
        &mut self,
        make: impl FnOnce(u32) -> ControlMsg,
        hooks: &mut Hooks<'_>,
    ) -> Result<ControlMsg, CtlError> {
        let call = self.next_call;
        self.next_call = self.next_call.checked_add(1).unwrap_or(1);
        self.send(make(call))?;
        let mut cancelled: Option<Instant> = None;
        loop {
            if self.last_sent.elapsed() >= PING_AFTER {
                self.nonce = self.nonce.wrapping_add(1);
                self.send(ControlMsg::Ping { nonce: self.nonce })?;
            }
            let step = Instant::now() + POLL;
            match self.port.next(step)? {
                None => {
                    if cancelled.is_none()
                        && hooks.interrupt.is_some_and(|f| f.load(Ordering::Acquire))
                    {
                        self.send(ControlMsg::CallCancel { call })?;
                        cancelled = Some(Instant::now());
                    }
                    if cancelled.is_some_and(|t| t.elapsed() > CANCEL_WAIT) {
                        return Err(CtlError::Cancelled);
                    }
                }
                Some(m) => match answer_of(&m) {
                    Some(n) if n == call => {
                        return match m {
                            ControlMsg::CallError { name, message, .. } => {
                                Err(CtlError::Refused { name, message })
                            }
                            other => Ok(other),
                        };
                    }
                    // An answer to an earlier call (one given up on).
                    Some(_) => {}
                    None => match m {
                        ControlMsg::Bye { reason } => return Err(CtlError::Closed(reason)),
                        ControlMsg::Error { code, message, .. } => {
                            return Err(CtlError::Daemon { code, message });
                        }
                        other => {
                            if let Some(f) = hooks.other.as_mut() {
                                f(other);
                            }
                        }
                    },
                },
            }
        }
    }

    /// Sends an in-order request on the attachment (`EventsSubscribe`) and
    /// waits for `want`.
    pub(crate) fn request(
        &mut self,
        m: ControlMsg,
        want: fn(&ControlMsg) -> bool,
    ) -> Result<ControlMsg, CtlError> {
        self.last_sent = Instant::now();
        request(self.port.as_mut(), m, REQUEST_WAIT, want, None)
    }

    fn send(&mut self, m: ControlMsg) -> Result<(), CtlError> {
        self.last_sent = Instant::now();
        self.port.send(m).map_err(CtlError::Client)
    }

    /// The features its hello agreed on.
    pub(crate) fn features(&self) -> u64 {
        self.port.features()
    }

    /// The connection, for a program that sends calls on it without
    /// waiting for each answer (the MCP server's shared attachments).
    pub(crate) fn into_port(self) -> Box<dyn CallPort> {
        self.port
    }
}

/// Something calls can be sent on, one answer per call: an [`Attachment`]
/// of a command, or one of the MCP server's shared attachments, on which
/// several calls wait at once.
pub(crate) trait Caller {
    /// Sends the call `make` builds with a fresh number, and waits for its
    /// answer (`CallError` is [`CtlError::Refused`]). `hooks.interrupt`
    /// withdraws it with `CallCancel` once.
    fn call(
        &mut self,
        make: impl FnOnce(u32) -> ControlMsg,
        hooks: &mut Hooks<'_>,
    ) -> Result<ControlMsg, CtlError>;
}

impl Caller for Attachment {
    fn call(
        &mut self,
        make: impl FnOnce(u32) -> ControlMsg,
        hooks: &mut Hooks<'_>,
    ) -> Result<ControlMsg, CtlError> {
        Attachment::call(self, make, hooks)
    }
}

/// Fails with [`CtlError::Version`] (exit 5) unless `features`, what a
/// hello agreed on, hold the bit of programs that drive sessions: a command
/// that needs it asks this before it sends anything new, so that an older
/// service never half-does it.
#[allow(dead_code)] // the commands of programs that drive sessions use it
pub(crate) fn need_automation(granted: u64) -> Result<(), CtlError> {
    if granted & features::AUTOMATION == 0 {
        return Err(CtlError::Version);
    }
    Ok(())
}

/// A connection for token requests (not a control attachment): the hello
/// must have agreed on the control calls.
pub(crate) fn token_port(c: &dyn Connector) -> Result<Box<dyn CallPort>, CtlError> {
    let port = c.calls(None, features::CONTROL | features::ZSTD)?;
    if port.features() & features::CONTROL == 0 {
        return Err(CtlError::Version);
    }
    Ok(port)
}

/// Sends a token request on `port` and waits for its answer, as long as
/// any in-order request; Ctrl+C gives up on it.
pub(crate) fn token_request(
    port: &mut dyn CallPort,
    m: ControlMsg,
    want: fn(&ControlMsg) -> bool,
    interrupt: &AtomicBool,
) -> Result<ControlMsg, CtlError> {
    request(port, m, REQUEST_WAIT, want, Some(interrupt))
}

/// The label a command's control attachment shows to the session's
/// clients: the program and the command.
pub(crate) fn label(cmd: &str) -> String {
    format!("{} {cmd}", crabitty_brand::BINARY_NAME)
}

/// `<P>_PANE` of this process: a daemon pane id.
pub(crate) fn pane_from_env() -> Option<u64> {
    let v = std::env::var(crabitty_core::env::pane_variable()).ok()?;
    if v.is_empty() || v.len() > 20 || !v.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    v.parse().ok()
}

// ------------------------------------------------------------ commands

/// What the control commands need besides the connector and the console.
pub(crate) struct CtlEnv<'a> {
    /// The OS keychain (the caller's tokens).
    pub keychain: &'a dyn crabitty_keychain::Keychain,
    /// `<P>_PANE` of this process.
    pub pane: Option<u64>,
    /// Set by Ctrl+C.
    pub interrupt: &'a AtomicBool,
}

/// Prints `v` as one line of JSON.
pub(crate) fn print_json(out: &mut dyn std::io::Write, v: &serde_json::Value) {
    let _ = writeln!(out, "{}", json_text(v));
    let _ = out.flush();
}

/// Reports `e`: a `--json` error object on standard output, else the
/// sentence on standard error; the exit status.
pub(crate) fn fail(con: &mut super::run::Console<'_>, json: bool, e: &CtlError) -> u8 {
    if json {
        print_json(
            con.out,
            &serde_json::json!({
                "v": 1,
                "error": { "name": e.name(), "message": e.message() },
            }),
        );
    } else {
        let _ = writeln!(con.err, "{}: {}", crabitty_brand::BINARY_NAME, e.message());
    }
    e.exit()
}

/// The place of this process.
pub(crate) fn place<'a>(con: &'a super::run::Console<'_>, env: &CtlEnv<'_>) -> Place<'a> {
    Place {
        inside: con.inside.as_ref(),
        pane: env.pane,
    }
}

/// Runs a control API command; the exit status.
pub(crate) fn run(
    cmd: &crabitty_core::launch::control::ControlCommand,
    c: &dyn Connector,
    con: &mut super::run::Console<'_>,
    env: &CtlEnv<'_>,
) -> u8 {
    use crabitty_core::launch::control::ControlCommand as C;
    match cmd {
        C::Send(a) => super::send::run(a, c, con, env),
        C::Capture(a) => super::capture::run(a, c, con, env),
        C::Wait(a) => super::wait::run(a, c, con, env),
        C::Run(a) => super::exec::run(a, c, con, env),
        C::Watch(a) => super::watch::run(a, c, con, env),
        C::Commands(a) => super::commands::run(a, c, con, env),
        C::Token(op) => super::token::run(op, c, con, env),
        // The server owns standard input and output itself (`ctl/mod.rs`
        // starts it before any console exists).
        C::Mcp(_) => fail(
            con,
            false,
            &CtlError::Usage("mcp runs on its own standard input and output".into()),
        ),
    }
}

/// The JSON names of a read cursor and a pane id.
pub(crate) fn cursor_json(c: &crabitty_session_proto::control::ReadCursor) -> serde_json::Value {
    serde_json::Value::String(crabitty_core::launch::control::cursor_text(c))
}

/// The JSON Schema of the error object every `--json` command prints when
/// it fails.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const ERROR_SCHEMA: &str = include_str!("error-schema.json");
