//! The agents channel over the reused agents model (MAGENTS; mobile spec
//! 9, 18.1, 11.2 `AgentsChannel`).
//!
//! The channel's schema, sanitiser and command lines are
//! `plugins/agents/src/{schema,sanitize,cmdline}.rs` and the
//! platform-neutral model is `plugins/agents-ui/src/model.rs`, all compiled
//! into this crate with `#[path]` (the model names the others
//! `crate::schema` and so on, so they sit at the crate root). One channel is
//! one model "remote" (channel 0); [`channel`] turns the model's state into
//! the records of 11.2 and its effects into `AgentsEvents` calls.
//!
//! Two ways in: an attached session opens the channel through
//! [`open_over`] with its own [`ChannelPipe`] and pushes what arrives into
//! the returned [`ChannelFeed`] (MTERM); `MobileCore::agents` opens it on a
//! connection without an attachment ([`unattached`], feature bit 13,
//! session-client's `open_channel`).
//!
//! Only admin devices answer permission requests (9): `decide` is refused
//! here, without sending anything, unless the plugin's `hello` said
//! `can_decide` and the opener's admin flag allows it. The core never
//! answers on its own or on a timer. `can_decide` is read from the raw
//! `hello` (`can_decide`, 18.3; absent means false), so this compiles
//! against the schema with or without that field.
//!
//! Contract with the shells (also in `channel.rs`): `on_transcript` carries
//! only entries new since the last callback; `on_result`'s `op` is exactly
//! `"decide"` or `"prompt"`; a session id here is the agents plugin's
//! session key (`<agent>:<session id>`), and for `plugin:agents/*` push
//! kinds the notification's `session` field is that AGENT session id, so a
//! shell opens the agents screen of the host and selects it.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use crate::api::ctx::{Ctx, Signal};
use crate::api::rt::Completion;
use crate::api::{
    AgentSession, AgentsChannel, AgentsEvents, CoreError, MobilePlatform, PermissionRequest,
    TranscriptEntry,
};

mod channel;
#[allow(dead_code)] // the GUI's views (rows, status, demo) are not used on a phone
#[path = "../../../../plugins/agents-ui/src/model.rs"]
mod model;
mod unattached;

#[cfg(test)]
mod tests;
// The real path against the test daemon (host-only: sessiond is a Linux
// dev-dependency).
#[cfg(all(test, target_os = "linux"))]
mod daemon_tests;

use channel::Shared;

/// The agents plugin's id (`plugins/agents/plugin.toml`).
pub const AGENTS_PLUGIN: &str = "io.zerkersec.agents";
/// The channel's name (`[[channel]] name`).
pub const AGENTS_CHANNEL: &str = "agents";

/// How long channels stay open after `on_background` (5.9: Android 30 s
/// after `onStop`; iOS until the background task ends, at most 25 s).
fn grace(platform: MobilePlatform) -> Duration {
    match platform {
        MobilePlatform::Android => Duration::from_secs(30),
        MobilePlatform::Ios => Duration::from_secs(25),
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One open channel this module tracks (for closing on background and
/// forgetting).
struct Open {
    /// The host it was opened to without an attachment; `None` for a
    /// channel over an attachment (its session closes it).
    host: Option<String>,
    shared: Weak<Shared>,
}

/// The module's state in [`Ctx`] (MAGENTS's own type).
#[derive(Default)]
pub struct State {
    open: Mutex<Vec<Open>>,
    /// Bumped by every `Foreground`, `Background` and `Shutdown`: a grace
    /// timer acts only if nothing happened since it started.
    epoch: AtomicU64,
}

impl std::fmt::Debug for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("State")
            .field("open", &lock(&self.open).len())
            .finish_non_exhaustive()
    }
}

impl State {
    fn track(&self, host: Option<String>, shared: &Arc<Shared>) {
        let mut open = lock(&self.open);
        open.retain(|o| o.shared.strong_count() > 0);
        open.push(Open {
            host,
            shared: Arc::downgrade(shared),
        });
    }

    /// Closes every tracked channel matching `pred`.
    fn close_where(&self, reason: &str, pred: impl Fn(&Open) -> bool) {
        let doomed: Vec<Arc<Shared>> = {
            let mut open = lock(&self.open);
            let mut out = Vec::new();
            open.retain(|o| {
                if pred(o) {
                    out.extend(o.shared.upgrade());
                    false
                } else {
                    o.shared.strong_count() > 0
                }
            });
            out
        };
        for s in doomed {
            s.shut(reason);
        }
    }

    /// The number of channels still open (tests).
    #[cfg(test)]
    pub(crate) fn open_count(&self) -> usize {
        lock(&self.open)
            .iter()
            .filter_map(|o| o.shared.upgrade())
            .filter(|s| !s.is_closed())
            .count()
    }
}

/// One open channel (`AgentsChannel`'s inner value). `Send + Sync`.
pub struct Channel {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for Channel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Channel").finish_non_exhaustive()
    }
}

/// The sending half of a plugin channel the agents model runs over (W0
/// seam: MTERM implements it over an attached session's link).
pub trait ChannelPipe: Send + Sync {
    /// Sends one channel message (the agents schema's JSON).
    fn send(&self, message: Vec<u8>) -> Result<(), CoreError>;
    /// Closes the channel.
    fn close(&self);
}

/// The receiving half: the opener pushes what the daemon sends.
pub struct ChannelFeed {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for ChannelFeed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChannelFeed").finish_non_exhaustive()
    }
}

#[allow(dead_code)] // W0 seam: MTERM pushes into it
impl ChannelFeed {
    /// One message from the plugin.
    pub fn message(&self, message: &[u8]) {
        self.shared.receive(message);
    }

    /// The channel closed (`reason` is the core's own text).
    pub fn closed(&self, reason: &str) {
        self.shared.closed_by_peer(reason);
    }

    /// The opener's admin flag changed (its role was lowered or raised).
    pub fn set_admin(&self, admin: bool) {
        self.shared.set_admin(admin);
    }
}

/// Opens the agents model over `pipe`; `admin` is this attachment's admin
/// flag (`can_decide`, 9). Sends `hello` and `list`.
#[allow(dead_code)] // W0 seam: MTERM calls it
pub fn open_over(
    pipe: Arc<dyn ChannelPipe>,
    admin: bool,
    events: Arc<dyn AgentsEvents>,
) -> Result<(Arc<AgentsChannel>, ChannelFeed), CoreError> {
    let shared = Shared::open(pipe, admin, events)?;
    Ok((
        AgentsChannel::new(Channel {
            shared: Arc::clone(&shared),
        }),
        ChannelFeed { shared },
    ))
}

/// Every [`Signal`]: `Background` closes the channels after the grace
/// (12.2), `Foreground` keeps them, `HostForgotten` closes that host's,
/// `Shutdown` and `EverythingForgotten` close all.
pub fn on_signal(ctx: &Arc<Ctx>, s: &Signal) {
    let st = &ctx.agents;
    match s {
        Signal::Foreground => {
            st.epoch.fetch_add(1, Ordering::SeqCst);
        }
        Signal::Background => {
            let mine = st.epoch.fetch_add(1, Ordering::SeqCst) + 1;
            let deadline = ctx.clock.now() + grace(ctx.config.platform);
            let weak = Arc::downgrade(ctx);
            // A small timer thread of its own: the pool's threads are for
            // requests, and the grace must pass on the core's clock.
            let _ = std::thread::Builder::new()
                .name("agents-grace".into())
                .spawn(move || {
                    loop {
                        let Some(ctx) = weak.upgrade() else { return };
                        if ctx.agents.epoch.load(Ordering::SeqCst) != mine {
                            return;
                        }
                        if ctx.clock.now() >= deadline {
                            ctx.agents
                                .close_where("the app went to the background", |_| true);
                            return;
                        }
                        drop(ctx);
                        std::thread::sleep(Duration::from_millis(50));
                    }
                });
        }
        Signal::Shutdown | Signal::EverythingForgotten => {
            st.epoch.fetch_add(1, Ordering::SeqCst);
            st.close_where("the channel was closed", |_| true);
        }
        Signal::HostForgotten { host } => {
            st.close_where("the host was forgotten", |o| {
                o.host.as_deref() == Some(host.as_str())
            });
        }
        _ => {}
    }
}

/// See `MobileCore::agents`: a connection to `host` without an
/// attachment, the agents channel on it.
pub fn agents(
    ctx: &Arc<Ctx>,
    host: String,
    events: Arc<dyn AgentsEvents>,
) -> Completion<Arc<AgentsChannel>> {
    let c = Arc::clone(ctx);
    ctx.pool.run(move || {
        let (pipe, admin, start) = unattached::connect(&c, &host)?;
        let shared = Shared::open(pipe, admin, events)?;
        c.agents.track(Some(host), &shared);
        start(Arc::clone(&shared));
        Ok(AgentsChannel::new(Channel { shared }))
    })
}

/// See `AgentsChannel::sessions`.
pub fn sessions(c: &Channel) -> Vec<AgentSession> {
    c.shared.sessions()
}

/// See `AgentsChannel::can_decide`.
pub fn can_decide(c: &Channel) -> bool {
    c.shared.can_decide()
}

/// See `AgentsChannel::subscribe`.
pub fn subscribe(c: &Channel, agent_session: String) {
    c.shared.subscribe(agent_session);
}

/// See `AgentsChannel::unsubscribe`.
pub fn unsubscribe(c: &Channel, agent_session: String) {
    c.shared.unsubscribe(&agent_session);
}

/// See `AgentsChannel::transcript`.
pub fn transcript(c: &Channel, agent_session: String) -> Vec<TranscriptEntry> {
    c.shared.transcript(&agent_session)
}

/// See `AgentsChannel::load_more`.
pub fn load_more(c: &Channel, agent_session: String) {
    c.shared.load_more(&agent_session);
}

/// See `AgentsChannel::pending`.
pub fn pending(c: &Channel) -> Vec<PermissionRequest> {
    c.shared.pending()
}

/// See `AgentsChannel::decide`: refused locally unless `can_decide`.
pub fn decide(c: &Channel, id: String, allow: bool) -> Result<(), CoreError> {
    c.shared.decide(&id, allow)
}

/// See `AgentsChannel::prompt`.
pub fn prompt(c: &Channel, agent_session: String, text: String) -> Result<(), CoreError> {
    c.shared.prompt(agent_session, &text)
}

/// See `AgentsChannel::close`.
pub fn close(c: &Channel) {
    c.shared.shut("the channel was closed");
}
