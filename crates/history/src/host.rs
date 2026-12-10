//! [`ClientHost`]: the host calls of the audit log's reading side
//! ([`crabitty_plugin_audit_log::remote::QueryApi`]) answered by a process
//! that runs no plugin host (the history command, the MCP server, the text
//! client).
//!
//! - `channels3.open-host(none, …)`: the session daemon's `audit` channel
//!   ([`Target`]): this computer's daemon over its local socket or named
//!   pipe (never started for a search), a host's daemon over ssh (`-H`), or
//!   a channel the caller opens itself (the text client's own connection).
//!   When this computer's daemon does not run, its log is read from disk
//!   instead, by a server of the `audit` protocol in this process over a
//!   reader that writes nothing ([`Target::Local`] `offline`).
//! - `channels4.open-host-quiet` (and `open-host` with a host): a marked
//!   computer over ssh that never asks anything: no askpass, so batch mode
//!   on every system, `ConnectTimeout=4`, and a deadline
//!   ([`HostOptions::deadline`]); at most [`HostOptions::max_dials`]
//!   computers are being contacted at once, the others wait their turn.
//! - `channels.send`, `channels.close`, `channels4.close-kind`,
//!   `channels3.close-detail`.
//!
//! Each channel's connection lives on a thread of its own; its events come
//! back through [`Driver::poll`]. How a channel ended is a
//! [`ReachKind`], mapped exactly as the window maps it (the functions
//! [`dial_kind`], [`open_kind`], [`close_kind`] and the daemon's sentences
//! in [`NO_PLUGIN_WORDS`] and [`REFUSED_WORDS`]).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};

use crabitty_core::session::ChannelCloseCause;
use crabitty_plugin_audit_log::drive::Driver;
use crabitty_plugin_audit_log::proto::{self, ServeInfo, Server, ServerIo};
use crabitty_plugin_audit_log::query;
use crabitty_plugin_audit_log::reader::{Ask, Reader, Ticket};
use crabitty_plugin_audit_log::record::Body;
use crabitty_plugin_audit_log::remote::{MAX_ALIAS, PLUGIN_ID};
use crabitty_plugin_audit_log::service::Host;
use crabitty_plugin_rpc::api::WitError;
use crabitty_plugin_rpc::capture::names as capture_names;
use crabitty_plugin_rpc::hosts::{self as rh, ReachKind};
use crabitty_plugin_rpc::remote::{
    ChannelEvent, ChannelOpened, ChannelPeer, ClientRole, CloseReason, names as channel_names,
};
use crabitty_plugin_rpc::value::{Bytes, Value};
use crabitty_session_client::{ClientError, Connection, HelloOptions, Timing, UnattachedChannel};
use crabitty_session_proto::msg::{ClientKind, RefuseReason};
use crabitty_session_transport::{Autostart, Endpoint, SshTarget, TransportError};

/// Marked computers being contacted at once at most (the others wait).
pub const MAX_DIALS: usize = 4;
/// How long a computer may take to answer, by default.
pub const DEADLINE: Duration = Duration::from_secs(8);
/// The seconds `ssh` waits for a connection (`-o ConnectTimeout`).
pub const CONNECT_TIMEOUT: u16 = 4;
/// The longest wait of a channel's thread for a message before it looks
/// for messages to send.
const STEP: Duration = Duration::from_millis(20);
/// The longest wait of [`Driver::poll`] while this process's own server
/// has questions out (its reader is asked again after it).
const LOOP_STEP: Duration = Duration::from_millis(10);

/// The sentence of the session daemon that does not run (the reading side
/// reads "is not running" as "nothing to read", not as an error).
pub const NOT_RUNNING: &str = "The session daemon is not running.";

/// The daemon's reasons for refusing a channel that mean the plugin or
/// channel is not there, or plugins do not run there (the window's list,
/// word for word).
pub const NO_PLUGIN_WORDS: [&str; 5] = [
    "the plugin is not running",
    "no such plugin",
    "the plugin serves no such channel",
    "plugins are not running",
    "plugin channels are not available",
];
/// The daemon's reasons for refusing a channel that mean this connection
/// may not open it (the window's list, word for word).
pub const REFUSED_WORDS: [&str; 4] = [
    "read-only clients cannot open this channel",
    "not attached",
    "the plugin refused the channel",
    "No connection can open this.",
];
/// What the session client says before why an open channel ended.
pub const CLOSED_PREFIX: &str = "the channel is closed: ";

// ------------------------------------------------- why, as a kind

/// The session transport's kind as the plugin RPC's: the same nine names,
/// converted by name.
fn reach_kind(k: crabitty_session_transport::ReachKind) -> ReachKind {
    ReachKind::parse(k.as_str()).unwrap_or(ReachKind::Other)
}

/// Why a connection could not be made (or was lost before an open was
/// answered), as a kind.
pub fn dial_kind(e: &ClientError) -> ReachKind {
    match e {
        ClientError::Transport(TransportError::Ssh(f)) => {
            reach_kind(crabitty_session_transport::ReachKind::from(f))
        }
        ClientError::Transport(TransportError::NotRunning | TransportError::Io(_))
        | ClientError::Timeout => ReachKind::Offline,
        ClientError::Transport(TransportError::Peer(_)) => ReachKind::Refused,
        ClientError::Refused {
            reason: RefuseReason::Version,
            ..
        } => ReachKind::TooOld,
        ClientError::Refused {
            reason: RefuseReason::Forbidden,
            ..
        } => ReachKind::Refused,
        _ => ReachKind::Other,
    }
}

/// Why an open failed after the connection was made, as a kind.
pub fn open_kind(e: &ClientError) -> ReachKind {
    match e {
        ClientError::Daemon { message, .. } => {
            let m = message.trim();
            if NO_PLUGIN_WORDS.contains(&m) {
                ReachKind::NoPlugin
            } else if REFUSED_WORDS.contains(&m)
                || (m.starts_with("Only a connection ") && m.ends_with(" can open this."))
            {
                ReachKind::Refused
            } else {
                ReachKind::Other
            }
        }
        ClientError::Unsupported(_) | ClientError::Timeout => ReachKind::Other,
        other => dial_kind(other),
    }
}

/// Why an open channel ended, as a kind: the connection lost is
/// `offline`, the plugin there stopping `no-plugin`, anything else `other`.
pub fn close_kind(cause: ChannelCloseCause) -> ReachKind {
    match cause {
        ChannelCloseCause::LinkEnded => ReachKind::Offline,
        ChannelCloseCause::PluginGone => ReachKind::NoPlugin,
        _ => ReachKind::Other,
    }
}

/// Why an open channel ended, from the session client's error.
pub fn close_cause(e: &ClientError) -> ChannelCloseCause {
    let t = e.to_string();
    match t.strip_prefix(CLOSED_PREFIX) {
        Some("the plugin stopped") => ChannelCloseCause::PluginGone,
        Some("a channel limit was exceeded") => ChannelCloseCause::Limit,
        Some("detached") => ChannelCloseCause::Detached,
        Some(_) => ChannelCloseCause::Normal,
        None => ChannelCloseCause::LinkEnded,
    }
}

fn reason_of(cause: ChannelCloseCause) -> CloseReason {
    match cause {
        ChannelCloseCause::PluginGone => CloseReason::PluginGone,
        ChannelCloseCause::Limit => CloseReason::Limit,
        ChannelCloseCause::Detached => CloseReason::Detached,
        ChannelCloseCause::Refused => CloseReason::Refused,
        _ => CloseReason::Normal,
    }
}

/// A sentence for the reading side's fallback: cleaned and bounded.
fn sentence(s: &str) -> String {
    query::clean(s, 256)
}

// ------------------------------------------------------- the pipes

/// One open `audit` channel as a thread uses it.
pub trait Pipe {
    /// Sends one message.
    fn send(&mut self, data: &[u8]) -> Result<(), ClientError>;
    /// The next message, waiting at most `timeout`; `Ok(None)` on timeout;
    /// `Err` once the channel ended.
    fn recv(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, ClientError>;
}

/// Gives `[session.host."<alias>"] remote_command` of the person's
/// configuration for an alias.
pub type RemoteCommand = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Opens the session daemon's `audit` channel itself (the text client's
/// own connection), within the time given.
pub type OpenPipe = Arc<dyn Fn(Duration) -> Result<Box<dyn Pipe>, ClientError> + Send + Sync>;

/// A channel with the connection it is on (the channel first: it closes
/// before its connection).
struct ConnPipe {
    ch: UnattachedChannel,
    _conn: Connection,
}

impl Pipe for ConnPipe {
    fn send(&mut self, data: &[u8]) -> Result<(), ClientError> {
        self.ch.send(data)
    }
    fn recv(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, ClientError> {
        self.ch.recv(timeout)
    }
}

impl Pipe for UnattachedChannel {
    fn send(&mut self, data: &[u8]) -> Result<(), ClientError> {
        UnattachedChannel::send(self, data)
    }
    fn recv(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, ClientError> {
        UnattachedChannel::recv(self, timeout)
    }
}

/// The hello of a reader: a command's connection, without control.
pub fn reader_hello() -> HelloOptions {
    let mut h = HelloOptions::new(ClientKind::Ctl, crabitty_brand::VERSION_TEXT);
    h.features &= !crabitty_session_proto::features::CONTROL;
    h
}

/// Opens the `audit` channel on a connection made with `transport`
/// within `within`; the kind and sentence of a failure.
fn open_on(
    transport: Dialled,
    hello: HelloOptions,
    within: Duration,
) -> Result<Box<dyn Pipe>, (ReachKind, String)> {
    let t = transport.map_err(|e| {
        let e = ClientError::Transport(e);
        (dial_kind(&e), sentence(&e.to_string()))
    })?;
    let timing = Timing {
        hello: within.min(Timing::default().hello),
        request: within,
        ..Timing::default()
    };
    let mut conn = Connection::open_with(t, hello, timing)
        .map_err(|e| (dial_kind(&e), sentence(&e.to_string())))?;
    let need = crabitty_session_proto::features::PLUGIN_CHANNELS
        | crabitty_session_proto::features::CHANNELS_UNATTACHED;
    if conn.server().features & need != need {
        return Err((
            ReachKind::TooOld,
            sentence("The session daemon there is too old to share its audit log."),
        ));
    }
    let ch = conn
        .open_channel(PLUGIN_ID, proto::CHANNEL)
        .map_err(|e| (open_kind(&e), sentence(&e.to_string())))?;
    Ok(Box::new(ConnPipe { ch, _conn: conn }))
}

// ------------------------------------------------------- the threads

enum Op {
    Send(Vec<u8>),
}

enum Ev {
    Opened(u64),
    Data(u64, Vec<u8>),
    Closed {
        chan: u64,
        reason: CloseReason,
        kind: Option<ReachKind>,
        detail: String,
    },
}

/// How a channel's thread gets its pipe.
/// A connection's transport, or why there is none.
type Dialled = Result<Box<dyn crabitty_session_transport::Transport>, TransportError>;

enum Job {
    Transport(Option<Dialled>, HelloOptions),
    Ssh(SshTarget, HelloOptions),
    Custom(OpenPipe),
}

impl Job {
    fn open(self, within: Duration) -> Result<Box<dyn Pipe>, (ReachKind, String)> {
        match self {
            Self::Transport(t, hello) => {
                open_on(t.unwrap_or(Err(TransportError::NotRunning)), hello, within)
            }
            Self::Ssh(target, hello) => open_on(
                crabitty_session_transport::connect_ssh(&target),
                hello,
                within,
            ),
            Self::Custom(f) => f(within).map_err(|e| (open_kind(&e), sentence(&e.to_string()))),
        }
    }
}

/// A channel's thread: opens the pipe, then carries messages both ways
/// until the channel ends or this side lets go.
fn serve(chan: u64, job: Job, within: Duration, ops: Receiver<Op>, ev: Sender<Ev>) {
    let mut pipe = match job.open(within) {
        Ok(p) => p,
        Err((kind, detail)) => {
            let _ = ev.send(Ev::Closed {
                chan,
                reason: CloseReason::Refused,
                kind: Some(kind),
                detail,
            });
            return;
        }
    };
    if ev.send(Ev::Opened(chan)).is_err() {
        return;
    }
    loop {
        loop {
            match ops.try_recv() {
                Ok(Op::Send(b)) => {
                    if let Err(e) = pipe.send(&b) {
                        // Over the daemon's cap for one message: dropped,
                        // the channel stays (as the window does).
                        if matches!(
                            e,
                            ClientError::Protocol(
                                crabitty_session_proto::ProtoError::TooLarge { .. }
                            )
                        ) {
                            continue;
                        }
                        let cause = close_cause(&e);
                        let _ = ev.send(Ev::Closed {
                            chan,
                            reason: reason_of(cause),
                            kind: Some(close_kind(cause)),
                            detail: sentence(&e.to_string()),
                        });
                        return;
                    }
                }
                Err(TryRecvError::Empty) => break,
                // This side let go: the pipe closes as it drops.
                Err(TryRecvError::Disconnected) => return,
            }
        }
        match pipe.recv(STEP) {
            Ok(Some(b)) => {
                if ev.send(Ev::Data(chan, b)).is_err() {
                    return;
                }
            }
            Ok(None) => {}
            Err(e) => {
                let cause = close_cause(&e);
                let _ = ev.send(Ev::Closed {
                    chan,
                    reason: reason_of(cause),
                    kind: Some(close_kind(cause)),
                    detail: sentence(&e.to_string()),
                });
                return;
            }
        }
    }
}

// ----------------------------------------------- the daemon offline

/// What this process's own server writes and asks.
struct LoopIo<'a> {
    reader: &'a Reader,
    info: &'a ServeInfo,
    out: &'a mut Vec<ChannelEvent>,
}

impl ServerIo for LoopIo<'_> {
    fn send(&mut self, chan: u64, bytes: &[u8]) -> Result<(), bool> {
        self.out.push(ChannelEvent::Data(chan, bytes.to_vec()));
        Ok(())
    }
    fn close(&mut self, chan: u64) {
        self.out
            .push(ChannelEvent::Closed(chan, CloseReason::Normal));
    }
    fn ask(&mut self, t: Ticket, a: Ask) {
        self.reader.ask(t, a);
    }
    fn cancel(&mut self, t: Ticket) -> bool {
        self.reader.cancel(t)
    }
    // A reader writes nothing: no access record in a log read from disk.
    fn access(&mut self, _: &Body) {}
    fn info(&mut self) -> ServeInfo {
        self.info.clone()
    }
}

/// The session daemon's log read from disk, served in this process over
/// the `audit` protocol, so the reading side asks it exactly as it asks
/// the daemon.
pub struct Offline {
    server: Server,
    reader: Arc<Reader>,
    info: ServeInfo,
}

impl std::fmt::Debug for Offline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Offline").finish_non_exhaustive()
    }
}

impl Offline {
    /// Over a reader of the daemon's data folder that writes nothing
    /// ([`crate::offline::OfflineLog`]) and what it says in its `Hello`.
    pub fn new(reader: Arc<Reader>, info: ServeInfo) -> Self {
        Self {
            server: Server::new(),
            reader,
            info,
        }
    }

    fn with_io(
        &mut self,
        out: &mut Vec<ChannelEvent>,
        f: impl FnOnce(&mut Server, &mut dyn ServerIo),
    ) {
        let mut io = LoopIo {
            reader: &self.reader,
            info: &self.info,
            out,
        };
        f(&mut self.server, &mut io);
    }

    fn open(&mut self, chan: u64, out: &mut Vec<ChannelEvent>) {
        self.server.on_peer(ChannelPeer { chan, admin: true });
        let opened = ChannelOpened {
            chan,
            client: 0,
            role: ClientRole::ReadWrite,
            name: proto::CHANNEL.to_owned(),
        };
        let mut own = Vec::new();
        self.with_io(&mut own, |s, io| {
            s.on_event(io, ChannelEvent::Opened(opened.clone()))
        });
        // The reading side hears that its channel opened, then what the
        // server said (nothing, unless it refused).
        out.push(ChannelEvent::Opened(opened));
        out.extend(own);
    }

    fn data(&mut self, chan: u64, bytes: Vec<u8>, out: &mut Vec<ChannelEvent>) {
        self.with_io(out, |s, io| {
            s.on_event(io, ChannelEvent::Data(chan, bytes));
            s.flush(io);
        });
    }

    fn close(&mut self, chan: u64) {
        let mut dropped = Vec::new();
        self.with_io(&mut dropped, |s, io| {
            s.on_event(io, ChannelEvent::Closed(chan, CloseReason::Normal));
        });
    }

    /// Takes the reader's answers and sends them; whether questions are
    /// still out.
    fn pump(&mut self, out: &mut Vec<ChannelEvent>) -> bool {
        for (t, a) in self.reader.take() {
            if t & proto::SERVER_TICKET != 0 {
                self.server.on_answer(t, a);
            }
        }
        self.with_io(out, |s, io| s.flush(io));
        self.server.busy() || self.reader.outstanding() > 0
    }
}

// ------------------------------------------------------- the host

/// Where `channels3.open-host(none, …)` goes: the session daemon whose
/// log is "Sessions".
pub enum Target {
    /// This computer's daemon at `endpoint` (`None`: the user's own,
    /// `<P>_SESSIOND_SOCKET` first), never started; when it does not run,
    /// `offline` serves its log from disk (or, without it, the daemon's
    /// log is "not running": nothing to read).
    Local {
        /// The endpoint.
        endpoint: Option<PathBuf>,
        /// The daemon's log read from disk.
        offline: Option<Box<Offline>>,
    },
    /// A host's daemon over ssh (`-H HOST`), quietly.
    Host(String),
    /// A channel the caller opens.
    Custom(OpenPipe),
    /// No daemon is read.
    Nothing,
}

impl std::fmt::Debug for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Local { endpoint, offline } => f
                .debug_struct("Local")
                .field("endpoint", endpoint)
                .field("offline", &offline.is_some())
                .finish(),
            Self::Host(a) => f.debug_tuple("Host").field(a).finish(),
            Self::Custom(_) => f.write_str("Custom"),
            Self::Nothing => f.write_str("Nothing"),
        }
    }
}

/// How [`ClientHost`] reaches things.
pub struct HostOptions {
    /// The session daemon.
    pub service: Target,
    /// `[session.host."<alias>"] remote_command` of the person's
    /// configuration, for each alias dialled.
    pub remote_command: RemoteCommand,
    /// Computers being contacted at once at most ([`MAX_DIALS`]).
    pub max_dials: usize,
    /// How long one computer may take to answer ([`DEADLINE`]).
    pub deadline: Duration,
    /// The hello of every connection ([`reader_hello`]).
    pub hello: HelloOptions,
}

impl Default for HostOptions {
    fn default() -> Self {
        Self {
            service: Target::Nothing,
            remote_command: Arc::new(|_| None),
            max_dials: MAX_DIALS,
            deadline: DEADLINE,
            hello: reader_hello(),
        }
    }
}

impl std::fmt::Debug for HostOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostOptions")
            .field("service", &self.service)
            .field("max_dials", &self.max_dials)
            .field("deadline", &self.deadline)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum St {
    /// Waiting for a free place among the computers being contacted.
    Queued,
    /// Its thread is connecting.
    Dialing,
    /// Open.
    Open,
    /// Served by this process's own server.
    Loop,
    /// Ended.
    Closed,
}

struct Chan {
    /// The computer (`None`: the session daemon).
    alias: Option<String>,
    st: St,
    /// Counted among the computers being contacted.
    counted: bool,
    tx: Option<Sender<Op>>,
    job: Option<Job>,
    started: Option<Instant>,
    within: Duration,
    kind: Option<ReachKind>,
    detail: Option<String>,
}

/// The host calls of the reading side, answered in this process (see the
/// module).
pub struct ClientHost {
    opts: HostOptions,
    chans: BTreeMap<u64, Chan>,
    queue: VecDeque<u64>,
    next: u64,
    dialing: usize,
    tx: Sender<Ev>,
    rx: Receiver<Ev>,
    pending: Vec<ChannelEvent>,
    dialled: BTreeSet<String>,
}

impl std::fmt::Debug for ClientHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientHost")
            .field("opts", &self.opts)
            .field("channels", &self.chans.len())
            .field("dialing", &self.dialing)
            .finish_non_exhaustive()
    }
}

fn ok_unit() -> Vec<u8> {
    Ok::<(), WitError>(()).to_bytes()
}

impl ClientHost {
    /// A host with these options.
    pub fn new(opts: HostOptions) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            opts,
            chans: BTreeMap::new(),
            queue: VecDeque::new(),
            next: 0,
            dialing: 0,
            tx,
            rx,
            pending: Vec::new(),
            dialled: BTreeSet::new(),
        }
    }

    /// The computers a channel was asked for so far (aliases).
    pub fn dialled(&self) -> &BTreeSet<String> {
        &self.dialled
    }

    /// Whether the session daemon's log is being read from disk (the
    /// daemon does not run).
    pub fn service_offline(&self) -> bool {
        self.chans
            .values()
            .any(|c| c.alias.is_none() && c.st == St::Loop)
    }

    fn new_chan(&mut self, alias: Option<String>, within: Duration) -> u64 {
        self.next += 1;
        let id = self.next;
        self.chans.insert(
            id,
            Chan {
                alias,
                st: St::Queued,
                counted: false,
                tx: None,
                job: None,
                started: None,
                within,
                kind: None,
                detail: None,
            },
        );
        id
    }

    /// Ends `chan` now with `kind` and `detail`.
    fn end_now(&mut self, chan: u64, kind: Option<ReachKind>, detail: String, reason: CloseReason) {
        if let Some(c) = self.chans.get_mut(&chan) {
            if c.counted {
                c.counted = false;
                self.dialing = self.dialing.saturating_sub(1);
            }
            c.st = St::Closed;
            c.tx = None;
            c.job = None;
            c.kind = kind;
            c.detail = Some(detail);
            self.pending.push(ChannelEvent::Closed(chan, reason));
        }
        self.queue.retain(|c| *c != chan);
    }

    /// Starts the thread of `chan` with its job.
    fn start(&mut self, chan: u64, count: bool) {
        let Some(c) = self.chans.get_mut(&chan) else {
            return;
        };
        let Some(job) = c.job.take() else {
            return;
        };
        let (otx, orx) = mpsc::channel();
        let etx = self.tx.clone();
        let within = c.within;
        let spawned = std::thread::Builder::new()
            .name("history-channel".into())
            .spawn(move || serve(chan, job, within, orx, etx));
        match spawned {
            Ok(_) => {
                c.tx = Some(otx);
                c.st = St::Dialing;
                c.started = Some(Instant::now());
                if count {
                    c.counted = true;
                    self.dialing += 1;
                }
            }
            Err(e) => {
                let d = sentence(&e.to_string());
                self.end_now(chan, Some(ReachKind::Other), d, CloseReason::Normal);
            }
        }
    }

    /// Starts waiting computers while places are free.
    fn start_queued(&mut self) {
        while self.dialing < self.opts.max_dials.max(1) {
            let Some(chan) = self.queue.pop_front() else {
                break;
            };
            self.start(chan, true);
        }
    }

    /// A computer: queued for its turn.
    fn open_host(&mut self, alias: &str, within: Duration) -> Result<u64, WitError> {
        if alias.len() > MAX_ALIAS || crabitty_session_transport::validate_alias(alias).is_err() {
            return Err(WitError::Invalid("This is not an SSH alias.".into()));
        }
        self.dialled.insert(alias.to_owned());
        let chan = self.new_chan(Some(alias.to_owned()), within);
        let target = SshTarget {
            alias: alias.to_owned(),
            remote_command: (self.opts.remote_command)(alias),
            askpass: None,
            tool: PathBuf::new(),
            extra: Vec::new(),
            connect_timeout: Some(CONNECT_TIMEOUT),
        };
        if let Some(c) = self.chans.get_mut(&chan) {
            c.job = Some(Job::Ssh(target, self.opts.hello.clone()));
        }
        self.queue.push_back(chan);
        self.start_queued();
        Ok(chan)
    }

    /// The session daemon's channel.
    fn open_service(&mut self) -> Result<u64, WitError> {
        enum Plan {
            NotRunning,
            Offline,
            Job(Job),
        }
        let within = self.opts.deadline;
        let chan = self.new_chan(None, within);
        let hello = self.opts.hello.clone();
        let plan = match &self.opts.service {
            Target::Nothing => Plan::NotRunning,
            Target::Host(alias) => Plan::Job(Job::Ssh(
                SshTarget {
                    remote_command: (self.opts.remote_command)(alias),
                    alias: alias.clone(),
                    askpass: None,
                    tool: PathBuf::new(),
                    extra: Vec::new(),
                    connect_timeout: Some(CONNECT_TIMEOUT),
                },
                hello,
            )),
            Target::Custom(f) => Plan::Job(Job::Custom(Arc::clone(f))),
            Target::Local { endpoint, offline } => {
                let e = match endpoint {
                    Some(p) => Ok(Endpoint { path: p.clone() }),
                    None => crabitty_config::dirs::AppDirs::from_env()
                        .ok_or(TransportError::NotRunning)
                        .and_then(|d| Endpoint::from_env_or(&d)),
                };
                // Never started for a search.
                match e
                    .and_then(|e| crabitty_session_transport::connect_local(&e, Autostart::Never))
                {
                    Err(TransportError::NotRunning) if offline.is_some() => Plan::Offline,
                    Err(TransportError::NotRunning) => Plan::NotRunning,
                    t => Plan::Job(Job::Transport(Some(t), hello)),
                }
            }
        };
        match plan {
            Plan::NotRunning => {
                self.end_now(chan, None, NOT_RUNNING.to_owned(), CloseReason::Normal);
            }
            Plan::Offline => {
                let mut out = Vec::new();
                if let Target::Local {
                    offline: Some(o), ..
                } = &mut self.opts.service
                {
                    o.open(chan, &mut out);
                }
                self.pending.extend(out);
                if let Some(c) = self.chans.get_mut(&chan) {
                    c.st = St::Loop;
                }
            }
            Plan::Job(job) => {
                if let Some(c) = self.chans.get_mut(&chan) {
                    c.job = Some(job);
                }
                self.start(chan, false);
            }
        }
        Ok(chan)
    }

    fn send(&mut self, chan: u64, bytes: Vec<u8>) -> Result<(), WitError> {
        let Some(c) = self.chans.get(&chan) else {
            return Err(WitError::Gone);
        };
        match c.st {
            St::Open => match &c.tx {
                Some(tx) if tx.send(Op::Send(bytes)).is_ok() => Ok(()),
                _ => Err(WitError::Gone),
            },
            St::Loop => {
                let mut out = Vec::new();
                if let Target::Local {
                    offline: Some(o), ..
                } = &mut self.opts.service
                {
                    o.data(chan, bytes, &mut out);
                }
                self.take_loop_events(out);
                Ok(())
            }
            _ => Err(WitError::Gone),
        }
    }

    fn close(&mut self, chan: u64) {
        let Some(c) = self.chans.get_mut(&chan) else {
            return;
        };
        let was = c.st;
        if c.counted {
            c.counted = false;
            self.dialing = self.dialing.saturating_sub(1);
        }
        c.st = St::Closed;
        // The thread sees its side let go and closes the channel.
        c.tx = None;
        c.job = None;
        self.queue.retain(|x| *x != chan);
        if was == St::Loop
            && let Target::Local {
                offline: Some(o), ..
            } = &mut self.opts.service
        {
            o.close(chan);
        }
    }

    /// Events of this process's own server: a close it made ends the
    /// channel here too.
    fn take_loop_events(&mut self, out: Vec<ChannelEvent>) {
        for e in out {
            if let ChannelEvent::Closed(c, _) = &e
                && let Some(ch) = self.chans.get_mut(c)
            {
                ch.st = St::Closed;
            }
            self.pending.push(e);
        }
    }

    fn take_ev(&mut self, ev: Ev, out: &mut Vec<ChannelEvent>) {
        match ev {
            Ev::Opened(chan) => {
                let Some(c) = self.chans.get_mut(&chan) else {
                    return;
                };
                if c.st != St::Dialing {
                    return;
                }
                c.st = St::Open;
                if c.counted {
                    c.counted = false;
                    self.dialing = self.dialing.saturating_sub(1);
                }
                out.push(ChannelEvent::Opened(ChannelOpened {
                    chan,
                    client: 0,
                    role: ClientRole::ReadWrite,
                    name: proto::CHANNEL.to_owned(),
                }));
            }
            Ev::Data(chan, b) => {
                if self.chans.get(&chan).is_some_and(|c| c.st == St::Open) {
                    out.push(ChannelEvent::Data(chan, b));
                }
            }
            Ev::Closed {
                chan,
                reason,
                kind,
                detail,
            } => {
                let Some(c) = self.chans.get_mut(&chan) else {
                    return;
                };
                if matches!(c.st, St::Closed | St::Loop | St::Queued) {
                    return;
                }
                if c.counted {
                    c.counted = false;
                    self.dialing = self.dialing.saturating_sub(1);
                }
                c.st = St::Closed;
                c.tx = None;
                c.kind = kind;
                c.detail = Some(detail);
                out.push(ChannelEvent::Closed(chan, reason));
            }
        }
    }

    /// Channels whose connection did not open within their time: closed
    /// as offline (the thread is let go; ssh ends by its own timeout).
    fn expire(&mut self) {
        let now = Instant::now();
        let late: Vec<u64> = self
            .chans
            .iter()
            .filter(|(_, c)| {
                c.st == St::Dialing && c.started.is_some_and(|s| now.duration_since(s) >= c.within)
            })
            .map(|(id, _)| *id)
            .collect();
        for chan in late {
            let who = self
                .chans
                .get(&chan)
                .and_then(|c| c.alias.clone())
                .map_or_else(
                    || "The session daemon".to_owned(),
                    |a| query::clean(&a, MAX_ALIAS),
                );
            self.end_now(
                chan,
                Some(ReachKind::Offline),
                format!("{who} did not answer in time."),
                CloseReason::Normal,
            );
        }
    }

    fn offline_pump(&mut self) -> bool {
        let mut out = Vec::new();
        let busy = match &mut self.opts.service {
            Target::Local {
                offline: Some(o), ..
            } if self.chans.values().any(|c| c.st == St::Loop) => o.pump(&mut out),
            _ => false,
        };
        self.take_loop_events(out);
        busy
    }
}

impl Host for ClientHost {
    fn call(&mut self, name: &str, args: &[u8]) -> Result<Vec<u8>, String> {
        let bad = |e: crabitty_plugin_rpc::value::ValueError| format!("{name}: {e}");
        if name == capture_names::OPEN_HOST {
            let (host, plugin, chan_name) =
                <(Option<String>, String, String)>::from_bytes(args).map_err(bad)?;
            if plugin != PLUGIN_ID || chan_name != proto::CHANNEL {
                return Ok(Err::<u64, WitError>(WitError::Denied("audit".into())).to_bytes());
            }
            let r = match host {
                None => self.open_service(),
                Some(a) => {
                    let within = self.opts.deadline;
                    self.open_host(&a, within)
                }
            };
            return Ok(r.to_bytes());
        }
        if name == rh::names::OPEN_HOST_QUIET {
            let (alias, plugin, chan_name, ms) =
                <(String, String, String, u32)>::from_bytes(args).map_err(bad)?;
            if plugin != PLUGIN_ID || chan_name != proto::CHANNEL {
                return Ok(Err::<u64, WitError>(WitError::Denied("audit".into())).to_bytes());
            }
            let within = Duration::from_millis(u64::from(rh::clamp_quiet_timeout(ms)))
                .min(self.opts.deadline);
            return Ok(self.open_host(&alias, within).to_bytes());
        }
        if name == channel_names::CHANNELS_SEND {
            let (chan, Bytes(b)) = <(u64, Bytes)>::from_bytes(args).map_err(bad)?;
            return Ok(self.send(chan, b).to_bytes());
        }
        if name == channel_names::CHANNELS_CLOSE {
            let (chan,) = <(u64,)>::from_bytes(args).map_err(bad)?;
            self.close(chan);
            return Ok(ok_unit());
        }
        if name == rh::names::CLOSE_KIND {
            let (chan,) = <(u64,)>::from_bytes(args).map_err(bad)?;
            let k: rh::CloseKindResult = self.chans.get(&chan).and_then(|c| c.kind);
            return Ok(k.to_bytes());
        }
        if name == capture_names::CLOSE_DETAIL {
            let (chan,) = <(u64,)>::from_bytes(args).map_err(bad)?;
            let d: Option<String> = self.chans.get(&chan).and_then(|c| c.detail.clone());
            return Ok(d.to_bytes());
        }
        Err(format!("unknown function {name}"))
    }
}

impl Driver for ClientHost {
    fn poll(&mut self, wait: Duration) -> Vec<ChannelEvent> {
        self.start_queued();
        let busy = self.offline_pump();
        self.expire();
        let mut out = std::mem::take(&mut self.pending);
        if out.is_empty() {
            let wait = if busy { wait.min(LOOP_STEP) } else { wait };
            if let Ok(ev) = self.rx.recv_timeout(wait) {
                self.take_ev(ev, &mut out);
            }
            self.offline_pump();
            out.append(&mut self.pending);
        }
        while let Ok(ev) = self.rx.try_recv() {
            self.take_ev(ev, &mut out);
        }
        self.start_queued();
        out
    }
}

#[cfg(test)]
mod tests;
