//! The agents channel over the reused agents model (MAGENTS; mobile spec
//! 9, 18.1). MAGENTS compiles `plugins/agents/src/{schema,sanitize}.rs`
//! and `plugins/agents-ui/src/model.rs` here with `#[path]`.
//!
//! W0 stubs with the final signatures. One seam is fixed for MTERM: an
//! attached session opens the channel through [`open_over`] with its own
//! [`ChannelPipe`] and pushes what arrives into the returned
//! [`ChannelFeed`]; `MobileCore::agents` uses a connection without an
//! attachment (feature bit 13, session-client's `open_channel`).

use std::sync::Arc;

use crate::api::ctx::{Ctx, Signal};
use crate::api::rt::Completion;
use crate::api::{
    AgentSession, AgentsChannel, AgentsEvents, CoreError, PermissionRequest, TranscriptEntry,
};

/// The module's state in [`Ctx`] (MAGENTS's own type).
#[derive(Debug, Default)]
pub struct State {}

/// One open channel (`AgentsChannel`'s inner value). `Send + Sync`.
#[derive(Debug)]
pub struct Channel {}

#[allow(dead_code)] // W0 seam: MTERM implements it
/// The sending half of a plugin channel the agents model runs over (W0
/// seam: MTERM implements it over an attached session's link).
pub trait ChannelPipe: Send + Sync {
    /// Sends one channel message (the agents schema's JSON).
    fn send(&self, message: Vec<u8>) -> Result<(), CoreError>;
    /// Closes the channel.
    fn close(&self);
}

#[allow(dead_code)] // W0 seam between MTERM and MAGENTS
/// The receiving half: the opener pushes what the daemon sends (MAGENTS's
/// type; W0 fixed the methods).
#[derive(Debug)]
pub struct ChannelFeed {}

#[allow(dead_code)] // W0 seam between MTERM and MAGENTS
impl ChannelFeed {
    /// One message from the plugin.
    pub fn message(&self, message: &[u8]) {
        let _ = message;
    }

    /// The channel closed (`reason` is the core's own text).
    pub fn closed(&self, reason: &str) {
        let _ = reason;
    }
}

#[allow(dead_code)] // W0 seam: MTERM calls it
/// Opens the agents model over `pipe`; `admin` is this attachment's admin
/// flag (`can_decide`, 9).
pub fn open_over(
    pipe: Arc<dyn ChannelPipe>,
    admin: bool,
    events: Arc<dyn AgentsEvents>,
) -> Result<(Arc<AgentsChannel>, ChannelFeed), CoreError> {
    let _ = (pipe, admin, events, AgentsChannel::new, ChannelFeed {});
    Err(CoreError::NotImplemented)
}

/// Every [`Signal`] (`Background`: close channels after the grace, 12.2;
/// `HostForgotten`).
pub fn on_signal(ctx: &Arc<Ctx>, s: &Signal) {
    let _ = (ctx, s);
}

/// See `MobileCore::agents`.
pub fn agents(
    ctx: &Arc<Ctx>,
    host: String,
    events: Arc<dyn AgentsEvents>,
) -> Completion<Arc<AgentsChannel>> {
    let _ = (ctx, host, events);
    Completion::not_implemented()
}

/// See `AgentsChannel::sessions`.
pub fn sessions(c: &Channel) -> Vec<AgentSession> {
    let _ = c;
    Vec::new()
}

/// See `AgentsChannel::can_decide`.
pub fn can_decide(c: &Channel) -> bool {
    let _ = c;
    false
}

/// See `AgentsChannel::subscribe`.
pub fn subscribe(c: &Channel, agent_session: String) {
    let _ = (c, agent_session);
}

/// See `AgentsChannel::unsubscribe`.
pub fn unsubscribe(c: &Channel, agent_session: String) {
    let _ = (c, agent_session);
}

/// See `AgentsChannel::transcript`.
pub fn transcript(c: &Channel, agent_session: String) -> Vec<TranscriptEntry> {
    let _ = (c, agent_session);
    Vec::new()
}

/// See `AgentsChannel::load_more`.
pub fn load_more(c: &Channel, agent_session: String) {
    let _ = (c, agent_session);
}

/// See `AgentsChannel::pending`.
pub fn pending(c: &Channel) -> Vec<PermissionRequest> {
    let _ = c;
    Vec::new()
}

/// See `AgentsChannel::decide`.
pub fn decide(c: &Channel, id: String, allow: bool) -> Result<(), CoreError> {
    let _ = (c, id, allow);
    Err(CoreError::NotImplemented)
}

/// See `AgentsChannel::prompt`.
pub fn prompt(c: &Channel, agent_session: String, text: String) -> Result<(), CoreError> {
    let _ = (c, agent_session, text);
    Err(CoreError::NotImplemented)
}

/// See `AgentsChannel::close`.
pub fn close(c: &Channel) {
    let _ = c;
}
