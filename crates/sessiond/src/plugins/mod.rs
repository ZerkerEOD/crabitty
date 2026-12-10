//! The headless plugin host in the daemon (remote-sessions spec 16):
//! lazy start, hook ingress with pane verification, channel routing with
//! roles, prompts routed to clients, plugin events onto the bus; implements
//! [`msg::PluginsPort`](crate::msg::PluginsPort).
//!
//! Owner: WP-PHOST (spec 26.3).
//!
//! The daemon's graph links the plugin host (the plugin host crate with
//! `default-features = false`, spec 3.2) at its composition point, which
//! hands this module a [`BridgeFactory`] (the host's
//! `PlatformFactory::new().headless().with_secrets(..)`); this module itself
//! speaks only the core's [`PluginBridge`] seam. The host is created and
//! started on the first hook call, channel open, notification kind or bus
//! event (spec 16.1); a daemon used only for sessions never starts it, and
//! the host builds no engine until a component activates.
//!
//! Every outward effect goes through [`DaemonClients`], which the actor
//! implements: the actor calls [`DaemonPlugins::serve`] when the host's
//! waker posts `PluginMsg::RequestsReady`.

pub mod verify;

mod private_home;
pub use private_home::PrivateHomeFactory;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use crabitty_core::Waker;
use crabitty_core::layout::PaneId;
use crabitty_core::plugins::{
    BridgeFactory, BridgeStart, BusEvent, ChannelEnd, ChannelOpen, CommandStart, HookReplier,
    HookRequest, NotifyKinds, PaneAccess, PluginBridge, PluginRequest, PluginsConfig,
    RemoteRequest, UiEvent,
};
use crabitty_session_proto::ids::ChanId;
use crabitty_session_proto::msg::{
    ChannelCloseReason, ConfirmChoice, ConfirmPrompt, ControlMsg, Message,
    PluginMsg as ProtoPluginMsg, Role,
};

use crate::msg::{ChannelMsg, ConnId, HookCall, HookReplyTx, PluginsPort};

/// Hook calls per second per daemon (spec 16.3).
pub const HOOKS_PER_SECOND: u32 = 100;
/// Largest hook payload and reply (spec 16.3).
pub const MAX_HOOK_BYTES: usize = 1 << 20;
/// Most hook arguments (spec 6.13) and their size.
pub const MAX_HOOK_ARGS: usize = 16;
/// Largest hook argument.
pub const MAX_HOOK_ARG: usize = 4 << 10;
/// Channels one client may have open (spec 6.12).
pub const MAX_CLIENT_CHANNELS: usize = 16;
/// Largest channel message (spec 6.12).
pub const MAX_CHANNEL_MESSAGE: usize = 64 << 10;
/// Longest plugin id.
pub const MAX_PLUGIN_ID: usize = 255;

/// Whether a connection is an admin peer of the daemon (its
/// `PeerInfo.admin`; mobile spec 18.3). Called on the connection's thread
/// when it opens a plugin channel, so it must not wait for the actor.
pub type PeerAdmin = Arc<dyn Fn(ConnId) -> bool + Send + Sync>;

/// The transport kind of a connection (its `PeerInfo.kind`), for a served
/// channel's `peers`; `None` when it is not known. Called like
/// [`PeerAdmin`].
pub type PeerKindOf =
    Arc<dyn Fn(ConnId) -> Option<crabitty_session_transport::PeerKind> + Send + Sync>;

/// The kind a channel's host is told: `Tls` and `Broker` are paired
/// devices; an unknown kind counts as the least trusted (a shared account),
/// which no `peers` list admits.
pub fn channel_peer(
    kind: Option<crabitty_session_transport::PeerKind>,
) -> crabitty_core::plugins::ChannelPeer {
    use crabitty_core::plugins::ChannelPeer;
    use crabitty_session_transport::PeerKind;
    match kind {
        Some(PeerKind::Local) => ChannelPeer::Local,
        Some(PeerKind::Ssh) => ChannelPeer::Ssh,
        Some(PeerKind::Tls | PeerKind::Broker) => ChannelPeer::Device,
        Some(PeerKind::Shared) | None => ChannelPeer::Shared,
    }
}

/// What the plugins need from the daemon's actor (implemented by it; all
/// calls are made from [`DaemonPlugins::serve`] on the actor's thread, so
/// none may block).
pub trait DaemonClients {
    /// The most recently active read-write client attached to the daemon,
    /// for first-use grants and plugin confirmations (spec 16.4).
    fn prompt_target(&self) -> Option<ConnId>;
    /// Sends a message to a connection (control or plugin lane).
    fn send(&self, conn: ConnId, m: Message);
    /// `ui.notify` of a daemon plugin: a desktop-channel delivery
    /// attributed to the plugin (spec 14.4, 16.1).
    fn notify(&self, plugin: &str, title: &str, body: &str, urgency: u8);
    /// Opens a tab in a session (`open-in-session`, or `terminal.open`
    /// naming a session as its window): the new pane, or why not.
    fn open_pane(
        &self,
        session: Option<u64>,
        profile: Option<String>,
        argv: Option<Vec<String>>,
        cwd: Option<String>,
    ) -> Result<u64, String>;
    /// Opens a tab in a session whose program is the connection `launch`
    /// (`terminal3.open-ssh` naming a session): the daemon builds the
    /// program and keeps the facts with the pane. Default: the plain
    /// program as an ordinary open.
    fn open_ssh(
        &self,
        session: Option<u64>,
        launch: crabitty_core::remote_launch::RemoteLaunch,
    ) -> Result<u64, String> {
        self.open_pane(session, None, Some(launch.plain_argv()), None)
    }
    /// Types or pastes into a pane (`pty.write`, already checked by the
    /// host). The outcome goes back with [`DaemonPlugins::text_sent`].
    fn send_text(&self, w: PluginSend);
    /// Raises a plugin's event on the bus (`events2.emit`).
    fn raise(&self, e: crabitty_notify::Event);
    /// One line for the daemon's log (a plugin problem; never content).
    fn log(&self, line: &str);
}

/// A plugin's write to a pane, as the plugin host asked for it.
#[derive(Clone, PartialEq, Eq)]
pub struct PluginSend {
    /// The plugin's id (set by the host).
    pub plugin: String,
    /// The pane.
    pub pane: u64,
    /// The text.
    pub text: String,
    /// As a paste.
    pub paste: bool,
    /// The host waits for the outcome under this token.
    pub reply: Option<u64>,
}

impl std::fmt::Debug for PluginSend {
    // The text can hold a password.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginSend")
            .field("plugin", &self.plugin)
            .field("pane", &self.pane)
            .field("text", &self.text.len())
            .field("paste", &self.paste)
            .field("reply", &self.reply)
            .finish_non_exhaustive()
    }
}

/// How the daemon's plugins are built.
pub struct DaemonPluginsOptions {
    /// Creates the headless host.
    pub factory: Arc<dyn BridgeFactory>,
    /// `[plugins]` and `[plugin."<id>"]` of the daemon's config at its
    /// start (a reload replaces them: [`DaemonPlugins::reconfigure`]).
    pub config: PluginsConfig,
    /// The daemon's panes for plugins (`PaneAccess` over its sessions;
    /// `sessions`, `pane_pid` and `host_label` filled).
    pub panes: Arc<dyn PaneAccess>,
    /// The daemon's command log (the audit seam, spec 16.5).
    pub commands: Arc<crabitty_core::events::CommandLog>,
    /// Posts `ActorMsg::Plugin(PluginMsg::RequestsReady)`.
    pub waker: Arc<dyn Waker>,
    /// The host reference of plugin-raised events (id and label).
    pub host: crabitty_notify::HostRef,
}

impl std::fmt::Debug for DaemonPluginsOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DaemonPluginsOptions")
            .finish_non_exhaustive()
    }
}

/// A channel as the daemon routes it: the host sees a daemon-wide id, a
/// client its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Route {
    conn: ConnId,
    chan: ChanId,
    role: Role,
}

#[derive(Debug, Default)]
struct Channels {
    by_id: HashMap<u64, Route>,
    by_client: HashMap<(ConnId, ChanId), u64>,
    next: u64,
}

impl Channels {
    fn count(&self, conn: ConnId) -> usize {
        self.by_client.keys().filter(|(c, _)| *c == conn).count()
    }

    fn remove(&mut self, id: u64) -> Option<Route> {
        let r = self.by_id.remove(&id)?;
        self.by_client.remove(&(r.conn, r.chan));
        Some(r)
    }
}

/// A token bucket of `rate` per second.
#[derive(Debug)]
struct Rate {
    rate: f64,
    tokens: f64,
    last: Instant,
}

impl Rate {
    fn new(rate: u32) -> Self {
        Self {
            rate: f64::from(rate),
            tokens: f64::from(rate),
            last: Instant::now(),
        }
    }

    fn allow(&mut self) -> bool {
        let now = Instant::now();
        let dt = now.saturating_duration_since(self.last).as_secs_f64();
        self.tokens = (self.tokens + dt * self.rate).min(self.rate);
        self.last = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// A confirmation waiting for a client's answer.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Asked {
    plugin: String,
    conn: ConnId,
}

/// The daemon's plugins.
pub struct DaemonPlugins {
    options: DaemonPluginsOptions,
    bridge: Mutex<Option<Box<dyn PluginBridge>>>,
    /// The `[plugins]` and `[plugin."<id>"]` in force. Locked after
    /// `bridge` where both are held.
    config: Mutex<PluginsConfig>,
    start_failed: Mutex<Option<String>>,
    hook_rate: Mutex<Rate>,
    channels: Mutex<Channels>,
    /// Messages for clients produced outside `serve` (refusals at open).
    outbox: Mutex<Vec<(ConnId, Message)>>,
    asked: Mutex<HashMap<u64, Asked>>,
    denied_prompts: AtomicU64,
    dropped_channel_messages: AtomicU64,
    tree: Box<dyn verify::ProcTree + Send + Sync>,
    /// [`DaemonPlugins::set_peer_admin`]; unset: nobody is admin.
    peer_admin: Mutex<Option<PeerAdmin>>,
    /// [`DaemonPlugins::set_peer_kind`]; unset: every kind is unknown.
    peer_kind: Mutex<Option<PeerKindOf>>,
}

impl std::fmt::Debug for DaemonPlugins {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DaemonPlugins")
            .field("started", &self.is_started())
            .finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl DaemonPlugins {
    /// Nothing started yet.
    pub fn new(options: DaemonPluginsOptions) -> Self {
        Self::with_tree(options, Box::new(verify::ProcFs))
    }

    /// With another process tree (tests).
    pub fn with_tree(
        options: DaemonPluginsOptions,
        tree: Box<dyn verify::ProcTree + Send + Sync>,
    ) -> Self {
        // The process-wide switch of the core: the daemon's panes leave
        // the echo out before any plugin sees their output.
        crabitty_core::echo::set_hidden(options.config.plugins.hide_typed_echo);
        Self {
            config: Mutex::new(options.config.clone()),
            options,
            bridge: Mutex::new(None),
            start_failed: Mutex::new(None),
            hook_rate: Mutex::new(Rate::new(HOOKS_PER_SECOND)),
            channels: Mutex::new(Channels::default()),
            outbox: Mutex::new(Vec::new()),
            asked: Mutex::new(HashMap::new()),
            denied_prompts: AtomicU64::new(0),
            dropped_channel_messages: AtomicU64::new(0),
            tree,
            peer_admin: Mutex::new(None),
            peer_kind: Mutex::new(None),
        }
    }

    /// Sets how a channel open learns whether its connection is an admin
    /// peer (mobile spec 18.3: the host passes it to the serving plugin,
    /// which may reserve actions for admins, as the agents plugin does for
    /// answering permission requests). The daemon's composition point sets
    /// it from the connection registry's `PeerInfo.admin`; until it is set,
    /// every channel's client counts as not admin (fail closed).
    pub fn set_peer_admin(&self, f: PeerAdmin) {
        *lock(&self.peer_admin) = Some(f);
    }

    /// Sets how a channel open learns its connection's transport kind (a
    /// served channel's `peers`). Until it is set every kind is unknown,
    /// which a channel with `peers` refuses (fail closed).
    pub fn set_peer_kind(&self, f: PeerKindOf) {
        *lock(&self.peer_kind) = Some(f);
    }

    fn peer_kind_of(&self, conn: ConnId) -> Option<crabitty_session_transport::PeerKind> {
        let f = lock(&self.peer_kind).clone();
        f.and_then(|f| f(conn))
    }

    fn peer_is_admin(&self, conn: ConnId) -> bool {
        let f = lock(&self.peer_admin).clone();
        f.is_some_and(|f| f(conn))
    }

    /// Whether the host runs.
    pub fn is_started(&self) -> bool {
        lock(&self.bridge).is_some()
    }

    /// Confirmations denied because no read-write client was attached
    /// (spec 16.4: shown on the next attach).
    pub fn denied_prompts(&self) -> u64 {
        self.denied_prompts.load(Ordering::Relaxed)
    }

    /// Channel messages of read-only clients dropped (spec 6.12).
    pub fn dropped_channel_messages(&self) -> u64 {
        self.dropped_channel_messages.load(Ordering::Relaxed)
    }

    /// The host, started at the first need. `None` when it cannot start
    /// (plugins disabled, an error: logged once by `serve`).
    fn host(&self) -> MutexGuard<'_, Option<Box<dyn PluginBridge>>> {
        let mut b = lock(&self.bridge);
        if b.is_none() && lock(&self.start_failed).is_none() {
            let config = lock(&self.config).clone();
            let mut host = self.options.factory.create(&config);
            // A pane may run a command before the host's thread has read
            // which plugins it has and started one that listens to
            // commands: kept for it from now (the host claims the log and
            // lets it go when none listens).
            if config.plugins.enabled {
                self.options
                    .commands
                    .hold_for_start(Instant::now() + crabitty_core::events::MAX_START_HOLD);
            }
            let start = BridgeStart {
                waker: self.options.waker.clone(),
                panes: self.options.panes.clone(),
                commands: self.options.commands.clone(),
            };
            match host.start(start) {
                Ok(()) => {
                    host.configure(&config);
                    *b = Some(host);
                }
                Err(e) => {
                    self.options.commands.cancel_start_hold();
                    *lock(&self.start_failed) = Some(e.to_string());
                    self.options.waker.wake();
                }
            }
        }
        b
    }

    /// Hook pane verification (spec 16.3): the caller's parent chain
    /// reaches the named pane's shell.
    pub fn verify(
        &self,
        pane: Option<crabitty_session_proto::ids::PaneId>,
        pid: Option<u32>,
    ) -> bool {
        let (Some(pane), Some(pid)) = (pane, pid) else {
            return false;
        };
        let Some(shell) = self.options.panes.pane_pid(PaneId(pane.0)) else {
            return false;
        };
        verify::descends_from(self.tree.as_ref(), pid, shell)
    }

    /// A session was created or a client attached (`onSession`).
    pub fn session_activity(&self, session: u64) {
        if let Some(h) = self.host().as_mut() {
            h.session_activity(session);
        }
    }

    /// A command of a daemon pane ended with its end mark (OSC 133 D): one
    /// record for the command log the host reads (`commands` events for
    /// plugins that hold `terminal.commands`). The log counts it as missed
    /// while no host reads it; this starts none.
    pub fn command_finished(&self, record: crabitty_core::events::CommandRecord) {
        self.options.commands.push(record);
    }

    /// A capture event of a daemon pane's command (API 1.3 `begin`,
    /// `elevated`, `end`) for plugins that listen to commands; kept by the
    /// command log only while its reader is attached.
    pub fn capture(&self, event: crabitty_core::plugins::CaptureEvent) {
        self.options.commands.push_capture(event);
    }

    /// Whether a plugin listens to commands now (the looks for elevated
    /// rights are taken only then).
    pub fn listening(&self) -> bool {
        self.options.commands.is_attached()
    }

    /// The daemon's command log (capture ids and pane counts too).
    pub(crate) fn command_log(&self) -> Arc<crabitty_core::events::CommandLog> {
        Arc::clone(&self.options.commands)
    }

    /// What the daemon knows of the connection of a pane it started with
    /// ssh (plugin API 1.6, `on-pane-via`): when the pane opens and when
    /// its marks mode changes. Only forwarded when the host runs.
    pub fn pane_via(&self, via: crabitty_core::plugins::PaneVia) {
        if let Some(h) = lock(&self.bridge).as_mut() {
            h.pane_via(via);
        }
    }

    /// A pane started with command marks for `plugin` ended within
    /// seconds with an error and no mark (`on-ssh-marks-failed`). Only
    /// forwarded when the host runs.
    pub fn ssh_marks_failed(&self, plugin: &str, pane: crabitty_core::layout::PaneId, alias: &str) {
        if let Some(h) = lock(&self.bridge).as_mut() {
            h.ssh_marks_failed(plugin, pane, alias);
        }
    }

    /// A command started in a daemon pane (OSC 133 C): `command-started`.
    /// Only forwarded when the host runs (it never starts for this).
    pub fn command_started(&self, start: CommandStart) {
        if let Some(h) = lock(&self.bridge).as_mut() {
            h.command_started(start);
        }
    }

    /// The outcome of a plugin's write that the host waits for (token
    /// `token` of a [`PluginSend`]).
    pub fn text_sent(&self, token: u64, result: Result<(), String>) {
        if let Some(h) = lock(&self.bridge).as_mut() {
            h.text_sent(token, result);
        }
    }

    /// The waker that posts `RequestsReady` to the actor.
    pub fn waker(&self) -> Arc<dyn Waker> {
        Arc::clone(&self.options.waker)
    }

    /// The notification channel kinds plugins provide (starts the host:
    /// a rule needs a plugin channel kind, spec 16.1).
    pub fn notify_kinds(&self) -> Option<Arc<dyn NotifyKinds>> {
        self.host().as_ref().and_then(|h| h.notify_kinds())
    }

    /// A connection closed: its channels close (`detached` for the
    /// plugin) and its open questions are withdrawn.
    pub fn conn_closed(&self, conn: ConnId) {
        let ids: Vec<u64> = {
            let mut c = lock(&self.channels);
            let ids: Vec<u64> = c
                .by_id
                .iter()
                .filter(|(_, r)| r.conn == conn)
                .map(|(id, _)| *id)
                .collect();
            for id in &ids {
                c.remove(*id);
            }
            ids
        };
        if let Some(h) = lock(&self.bridge).as_mut() {
            for id in ids {
                h.channel_ended(id, crabitty_core::plugins::ChannelEnd::Detached);
            }
        }
        let gone: Vec<(u64, String)> = {
            let mut a = lock(&self.asked);
            let ids: Vec<u64> = a
                .iter()
                .filter(|(_, x)| x.conn == conn)
                .map(|(id, _)| *id)
                .collect();
            ids.into_iter()
                .filter_map(|id| a.remove(&id).map(|x| (id, x.plugin)))
                .collect()
        };
        if let Some(h) = lock(&self.bridge).as_mut() {
            for (id, plugin) in gone {
                h.ui_event(&plugin, UiEvent::Confirmed(id, false));
            }
        }
    }

    /// A client answered a confirmation (`ConfirmAnswer`). Only the client
    /// that was asked may answer (any other answer is ignored), and it
    /// approves only while it is read-write and an admin peer
    /// (supporter-services 13.3); otherwise its answer is a refusal.
    pub fn confirm_answer(
        &self,
        conn: ConnId,
        role: Role,
        admin: bool,
        id: u64,
        choice: ConfirmChoice,
    ) {
        let asked = {
            let mut a = lock(&self.asked);
            match a.get(&id) {
                Some(x) if x.conn == conn => a.remove(&id),
                _ => None,
            }
        };
        let Some(asked) = asked else { return };
        let yes = role == Role::ReadWrite
            && admin
            && matches!(choice, ConfirmChoice::Accept | ConfirmChoice::AcceptAlways);
        if let Some(h) = lock(&self.bridge).as_mut() {
            h.ui_event(&asked.plugin, UiEvent::Confirmed(id, yes));
        }
    }

    /// Serves what the host asked for (call on `RequestsReady`).
    pub fn serve(&self, clients: &dyn DaemonClients) {
        // Logged once; still remembered as failed (empty): no second start
        // until a reload changes the plugins' settings. One lock, so a
        // reload's reset is never undone here.
        let failed = match lock(&self.start_failed).as_mut() {
            Some(why) if !why.is_empty() => Some(std::mem::take(why)),
            _ => None,
        };
        if let Some(why) = failed {
            clients.log(&format!("plugins could not start: {why}"));
        }
        for (conn, m) in std::mem::take(&mut *lock(&self.outbox)) {
            clients.send(conn, m);
        }
        let (requests, remote) = match lock(&self.bridge).as_mut() {
            Some(h) => (h.take_requests(), h.take_remote_requests()),
            None => return,
        };
        let mut answers: Vec<(String, UiEvent)> = Vec::new();
        let mut opened: Vec<(String, u64, Result<crabitty_core::layout::PaneId, String>)> =
            Vec::new();
        for r in requests {
            match r {
                PluginRequest::Confirm {
                    plugin,
                    prompt,
                    request,
                    ..
                } => match clients.prompt_target() {
                    Some(conn) => {
                        lock(&self.asked).insert(
                            prompt,
                            Asked {
                                plugin: plugin.clone(),
                                conn,
                            },
                        );
                        clients.send(
                            conn,
                            Message::Control(ControlMsg::ConfirmRequest(ConfirmPrompt {
                                id: prompt,
                                plugin,
                                title: clip(&request.title, 256),
                                detail: clip(&request.detail, 4096),
                                accept: clip(&request.accept, 64),
                                destructive: request.destructive,
                                always: false,
                            })),
                        );
                    }
                    None => {
                        // Spec 16.4: denied for this call and counted.
                        self.denied_prompts.fetch_add(1, Ordering::Relaxed);
                        answers.push((plugin, UiEvent::Confirmed(prompt, false)));
                    }
                },
                PluginRequest::TextPrompt { plugin, prompt, .. }
                | PluginRequest::Pick { plugin, prompt, .. }
                | PluginRequest::ChooseFile { plugin, prompt, .. } => {
                    // No user interface in the daemon (spec 16.1).
                    answers.push((plugin, UiEvent::Cancelled(prompt)));
                }
                PluginRequest::Notify {
                    plugin,
                    title,
                    body,
                    urgency,
                } => clients.notify(&plugin, &title, &body, urgency),
                PluginRequest::OpenPane {
                    plugin,
                    token,
                    profile,
                    argv,
                    cwd,
                    window,
                    ..
                } => {
                    let r = clients
                        .open_pane(window.map(|w| w.0), profile, argv, cwd)
                        .map(crabitty_core::layout::PaneId);
                    opened.push((plugin, token, r));
                }
                // The daemon builds the connection's program and keeps
                // its facts with the pane.
                PluginRequest::OpenSsh {
                    plugin,
                    token,
                    launch,
                    window,
                    ..
                } => {
                    let r = clients
                        .open_ssh(window.map(|w| w.0), launch)
                        .map(crabitty_core::layout::PaneId);
                    opened.push((plugin, token, r));
                }
                PluginRequest::SendText {
                    plugin,
                    pane,
                    text,
                    paste,
                    reply,
                } => {
                    clients.send_text(PluginSend {
                        plugin,
                        pane: pane.0,
                        text,
                        paste,
                        reply,
                    });
                }
                PluginRequest::Problem { plugin, message }
                | PluginRequest::Refused { plugin, message } => {
                    clients.log(&format!(
                        "plugin {}: {}",
                        clip(&plugin, 255),
                        clip(&message, 512)
                    ));
                }
                PluginRequest::ContributionsChanged
                | PluginRequest::ClosePrompt { .. }
                | PluginRequest::ShowPanel(_)
                | PluginRequest::ClosePanel { .. }
                // Views answer `unsupported` in the daemon: never made.
                | PluginRequest::OpenView { .. }
                | PluginRequest::CloseView { .. }
                | PluginRequest::InvalidateView { .. }
                | PluginRequest::ViewAnswer { .. }
                | PluginRequest::Focus(_)
                | PluginRequest::SetClipboard(_) => {}
            }
        }
        for r in remote {
            self.remote_request(clients, r);
        }
        if let Some(h) = lock(&self.bridge).as_mut() {
            for (plugin, e) in answers {
                h.ui_event(&plugin, e);
            }
            for (plugin, token, r) in opened {
                h.pane_opened(
                    &plugin,
                    token,
                    r.map_err(crabitty_core::plugins::PaneOpenError::Other),
                );
            }
        }
    }

    fn remote_request(&self, clients: &dyn DaemonClients, r: RemoteRequest) {
        match r {
            RemoteRequest::ChannelOpened { chan } => {
                if let Some(route) = lock(&self.channels).by_id.get(&chan).copied() {
                    clients.send(
                        route.conn,
                        Message::Plugin(ProtoPluginMsg::ChannelOpened { chan: route.chan }),
                    );
                }
            }
            RemoteRequest::ChannelData { chan, bytes } => {
                if bytes.len() > MAX_CHANNEL_MESSAGE {
                    return;
                }
                if let Some(route) = lock(&self.channels).by_id.get(&chan).copied() {
                    clients.send(
                        route.conn,
                        Message::Plugin(ProtoPluginMsg::ChannelData {
                            chan: route.chan,
                            bytes,
                        }),
                    );
                }
            }
            RemoteRequest::ChannelClosed { chan, reason } => {
                let Some(route) = lock(&self.channels).remove(chan) else {
                    return;
                };
                let m = match reason {
                    ChannelEnd::Refused => ProtoPluginMsg::ChannelRefused {
                        chan: route.chan,
                        message: "the plugin refused the channel".into(),
                    },
                    // Its own sentence: the other side tells "switched
                    // off" from "not allowed" by it.
                    ChannelEnd::NotRunning => ProtoPluginMsg::ChannelRefused {
                        chan: route.chan,
                        message: "the plugin is not running".into(),
                    },
                    other => ProtoPluginMsg::ChannelClose {
                        chan: route.chan,
                        reason: match other {
                            ChannelEnd::PluginGone => ChannelCloseReason::PluginGone,
                            ChannelEnd::Limit => ChannelCloseReason::Limit,
                            ChannelEnd::Detached => ChannelCloseReason::Detached,
                            _ => ChannelCloseReason::Normal,
                        },
                    },
                };
                clients.send(route.conn, Message::Plugin(m));
            }
            RemoteRequest::Emit {
                plugin,
                id,
                event_type,
                data_json,
                time_ms,
            } => {
                if let Some(e) = plugin_event(
                    &self.options.host,
                    &plugin,
                    &id,
                    &event_type,
                    &data_json,
                    time_ms,
                ) {
                    clients.raise(e);
                }
            }
            // GUI side only.
            RemoteRequest::OpenRemoteChannel { .. } | RemoteRequest::OpenHostChannel { .. } => {}
        }
    }

    fn refuse(&self, conn: ConnId, chan: ChanId, message: &str) {
        lock(&self.outbox).push((
            conn,
            Message::Plugin(ProtoPluginMsg::ChannelRefused {
                chan,
                message: message.into(),
            }),
        ));
        self.options.waker.wake();
    }

    /// A configuration reload: the daemon's plugins follow `[plugins]` and
    /// `[plugin."<id>"]` as the window's do. A running host gets
    /// [`apply_reload`](crabitty_core::plugins::apply_reload) when they
    /// changed and the `ConfigReloaded` event either way; `plugins.enabled
    /// = false` stops it (its channels close for their clients); a host
    /// that does not run starts with `after` at the next need. Never blocks
    /// on the host except to stop it, which happens outside its lock.
    /// `plugins.hide_typed_echo` applies at once, whether or not the host
    /// runs.
    pub fn reconfigure(&self, after: PluginsConfig) {
        crabitty_core::echo::set_hidden(after.plugins.hide_typed_echo);
        let stopped = {
            let mut b = lock(&self.bridge);
            let before = std::mem::replace(&mut *lock(&self.config), after.clone());
            let changed = before != after;
            if !after.plugins.enabled {
                b.take()
            } else {
                match b.as_mut() {
                    Some(h) => {
                        if changed {
                            crabitty_core::plugins::apply_reload(h.as_mut(), &before, &after);
                        }
                        h.core_event(crabitty_core::plugins::CoreEvent::ConfigReloaded);
                    }
                    // Tried again at the next need.
                    None if changed => *lock(&self.start_failed) = None,
                    None => {}
                }
                None
            }
        };
        let Some(mut host) = stopped else { return };
        host.shutdown();
        drop(host);
        // Nobody serves the channels and questions of the stopped host.
        let routes: Vec<Route> = {
            let mut c = lock(&self.channels);
            c.by_client.clear();
            c.by_id.drain().map(|(_, r)| r).collect()
        };
        lock(&self.asked).clear();
        if routes.is_empty() {
            return;
        }
        lock(&self.outbox).extend(routes.into_iter().map(|r| {
            (
                r.conn,
                Message::Plugin(ProtoPluginMsg::ChannelClose {
                    chan: r.chan,
                    reason: ChannelCloseReason::PluginGone,
                }),
            )
        }));
        self.options.waker.wake();
    }

    /// Stops the host (daemon shutdown).
    pub fn shutdown(&self) {
        if let Some(mut h) = lock(&self.bridge).take() {
            h.shutdown();
        }
    }
}

fn clip(s: &str, max: usize) -> String {
    crabitty_core::plugins::clip_to(s, max)
}

/// The bus event of an `events2.emit` (spec 12.1): type
/// `plugin:<id>/<name>`, origin `plugin:<id>`, `data` the plugin's JSON
/// object with every field marked untrusted. `None` when anything does not
/// fit (the host checked it already; checked again here).
pub fn plugin_event(
    host: &crabitty_notify::HostRef,
    plugin: &str,
    id: &str,
    event_type: &str,
    data_json: &str,
    time_ms: u64,
) -> Option<crabitty_notify::Event> {
    let name = event_type
        .strip_prefix("plugin:")?
        .strip_prefix(plugin)?
        .strip_prefix('/')?;
    if data_json.len() > 4096 {
        return None;
    }
    let serde_json::Value::Object(data) = serde_json::from_str(data_json).ok()? else {
        return None;
    };
    let mut e = crabitty_notify::Event::new(
        crabitty_notify::EventKind::Plugin {
            id: plugin.to_owned(),
            name: name.to_owned(),
        },
        crabitty_notify::Origin::Plugin(plugin.to_owned()),
        host.clone(),
        time_ms,
    );
    if id.len() == 26 && id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        e.id = id.to_owned();
    }
    e.data = data;
    e.untrusted = e.untrusted_paths();
    Some(e)
}

/// A bus event as plugins receive it.
pub fn bus_event(e: &crabitty_notify::Event) -> BusEvent {
    BusEvent {
        id: e.id.clone(),
        event_type: e.kind.as_type(),
        time_ms: e.time_ms,
        origin: e.origin.to_string(),
        envelope_json: e.to_json(),
    }
}

impl PluginsPort for DaemonPlugins {
    /// Hook ingress (spec 16.3). Fail open on every path: a refusal drops
    /// `reply` without an answer, which is "no decision".
    fn hook(&self, c: HookCall, reply: HookReplyTx) {
        if !lock(&self.hook_rate).allow() {
            return;
        }
        let Some((hook, rest)) = c.args.split_first() else {
            return;
        };
        if c.plugin.is_empty()
            || c.plugin.len() > MAX_PLUGIN_ID
            || c.args.len() > MAX_HOOK_ARGS
            || c.args.iter().any(|a| a.len() > MAX_HOOK_ARG)
            || c.payload.len() > MAX_HOOK_BYTES
        {
            return;
        }
        // The reader's flag is not trusted: verification is done here.
        let verified = self.verify(c.pane, c.pid);
        let call = HookRequest {
            plugin: c.plugin,
            hook: hook.clone(),
            args: rest.to_vec(),
            payload: c.payload,
            pane: c.pane.map(|p| PaneId(p.0)),
            verified,
        };
        let replier = HookReplier::new(move |r: Option<Vec<u8>>| {
            reply.send(r.filter(|b| b.len() <= MAX_HOOK_BYTES));
        });
        match self.host().as_mut() {
            Some(h) => h.hook(call, replier),
            None => replier.send(None),
        }
    }

    /// Channel routing (spec 6.12): ids are per connection on the wire and
    /// daemon-wide in the host; a client writes only to its own channels;
    /// a read-only client's messages are dropped and counted here and again
    /// in the host.
    fn channel(&self, m: ChannelMsg) {
        match m {
            ChannelMsg::Open {
                conn,
                client,
                role,
                chan,
                plugin,
                name,
            } => {
                let id = {
                    let mut c = lock(&self.channels);
                    if c.by_client.contains_key(&(conn, chan)) {
                        drop(c);
                        return self.refuse(conn, chan, "the channel id is in use");
                    }
                    if c.count(conn) >= MAX_CLIENT_CHANNELS {
                        drop(c);
                        return self.refuse(conn, chan, "at most 16 channels per client");
                    }
                    c.next += 1;
                    let id = c.next;
                    c.by_id.insert(id, Route { conn, chan, role });
                    c.by_client.insert((conn, chan), id);
                    id
                };
                // Asked before the host's lock is taken (the lookup reads
                // the connection registry).
                let admin = self.peer_is_admin(conn);
                let peer = channel_peer(self.peer_kind_of(conn));
                let r = match self.host().as_mut() {
                    Some(h) => h.channel_open(ChannelOpen {
                        chan: id,
                        client: client.0,
                        read_only: role != Role::ReadWrite,
                        // Mobile spec 18.3: the connection's `PeerInfo.admin`.
                        admin,
                        plugin,
                        name,
                        peer,
                    }),
                    None => Err("plugins are not running".into()),
                };
                if let Err(why) = r {
                    lock(&self.channels).remove(id);
                    self.refuse(conn, chan, &clip(&why, 4096));
                }
            }
            ChannelMsg::Data { conn, chan, bytes } => {
                let route = lock(&self.channels).by_client.get(&(conn, chan)).copied();
                let Some(id) = route else { return };
                let role = lock(&self.channels).by_id.get(&id).map(|r| r.role);
                if role != Some(Role::ReadWrite) {
                    self.dropped_channel_messages
                        .fetch_add(1, Ordering::Relaxed);
                    return;
                }
                if bytes.len() > MAX_CHANNEL_MESSAGE {
                    return;
                }
                if let Some(h) = lock(&self.bridge).as_mut() {
                    h.channel_data(id, bytes);
                }
            }
            ChannelMsg::Close { conn, chan } => {
                let id = {
                    let mut c = lock(&self.channels);
                    match c.by_client.get(&(conn, chan)).copied() {
                        Some(id) => {
                            c.remove(id);
                            Some(id)
                        }
                        None => None,
                    }
                };
                if let (Some(id), Some(h)) = (id, lock(&self.bridge).as_mut()) {
                    h.channel_close(id);
                }
            }
        }
    }

    /// Bus events for `events2` subscriptions and `onEvent`/`onSession`
    /// activation (they start the host: an activation event, spec 16.1).
    /// Quiet events alone never start it: they activate no plugin, so a
    /// host that does not run has nobody to hear them.
    fn bus_events(&self, e: &[crabitty_notify::Event]) {
        if e.is_empty() {
            return;
        }
        if e.iter().all(|x| x.kind.is_quiet()) {
            let list: Vec<BusEvent> = e.iter().map(bus_event).collect();
            if let Some(h) = lock(&self.bridge).as_mut() {
                h.bus_events(&list);
            }
            return;
        }
        let list: Vec<BusEvent> = e.iter().map(bus_event).collect();
        let sessions: Vec<u64> = e
            .iter()
            .filter(|x| x.kind == crabitty_notify::EventKind::SessionCreated)
            .filter_map(|x| x.session.as_ref().map(|s| s.id))
            .collect();
        if let Some(h) = self.host().as_mut() {
            for s in sessions {
                h.session_activity(s);
            }
            h.bus_events(&list);
        }
    }
}

/// Fuzz body of `hook_payload` (spec 23.4): the untrusted inputs of hook
/// ingress. The first byte cuts a `/proc/<pid>/stat` line (the parent
/// walk's parser) from the rest; the rest is a hook call (plugin id, hook
/// name and arguments separated by NUL, the payload after a second NUL
/// NUL) run through the ingress checks with no host, and an emitted event
/// (name and JSON data) built as the bus receives it. Never panics.
#[doc(hidden)]
pub fn fuzz_hook_payload(data: &[u8]) {
    let cut = usize::from(data.first().copied().unwrap_or(0)).min(data.len());
    let (stat, rest) = data.split_at(cut);
    let _ = verify::parse_stat_ppid(stat);
    let (head, payload) = match rest.windows(2).position(|w| w == [0, 0]) {
        Some(i) => (&rest[..i], rest[i + 2..].to_vec()),
        None => (rest, Vec::new()),
    };
    let mut words: Vec<String> = head
        .split(|&x| x == 0)
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    let plugin = if words.is_empty() {
        String::new()
    } else {
        words.remove(0)
    };
    let plugins = DaemonPlugins::new(DaemonPluginsOptions {
        factory: Arc::new(NoHost),
        config: PluginsConfig::default(),
        panes: Arc::new(crabitty_core::plugins::NoPanes),
        commands: Arc::new(crabitty_core::events::CommandLog::new()),
        waker: Arc::new(NoWake),
        host: crabitty_notify::HostRef::default(),
    });
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    plugins.hook(
        HookCall {
            conn: ConnId(1),
            plugin: plugin.clone(),
            args: words.clone(),
            payload: payload.clone(),
            pane: Some(crabitty_session_proto::ids::PaneId(1)),
            verified: true,
            pid: Some(1),
        },
        HookReplyTx(tx),
    );
    // Fail open: never an answer without a plugin.
    assert!(!matches!(rx.try_recv(), Ok(Some(_))));
    let name = words.first().map_or("", String::as_str);
    let json = String::from_utf8_lossy(&payload);
    if let Some(e) = plugin_event(
        &crabitty_notify::HostRef::default(),
        "dev.example.x",
        "01J00000000000000000000000",
        &format!("plugin:dev.example.x/{name}"),
        &json,
        0,
    ) {
        let _ = e.to_json();
        let _ = bus_event(&e);
    }
}

/// A factory whose host never starts (the fuzz body and tests).
#[doc(hidden)]
#[derive(Debug, Default)]
pub struct NoHost;

impl BridgeFactory for NoHost {
    fn create(&self, _config: &PluginsConfig) -> Box<dyn PluginBridge> {
        Box::new(crabitty_core::plugins::NullBridge::default())
    }
}

struct NoWake;

impl Waker for NoWake {
    fn wake(&self) {}
}

/// The plugins' settings as the daemon's plugin host gets them, at the
/// daemon's start and at every reload: `[plugins]` and `[plugin."<id>"]`
/// of `config`, with all of the daemon's plugins off when
/// `sessiond.plugins` is off (the setting "Run plugins for sessions").
pub fn config_of(config: &crabitty_config::Config) -> PluginsConfig {
    let mut p = PluginsConfig::of(config);
    p.plugins.enabled = p.plugins.enabled && config.sessiond.plugins;
    p
}

#[cfg(test)]
mod tests;
