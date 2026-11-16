//! The plugin side of the channel: what a service plugin (and the Rust
//! SDK's service runtime) uses. Single-threaded by design: the plugin
//! waits for the next host call with [`PluginConn::next_incoming`], answers it with
//! [`PluginConn::reply`], and may call the host from inside a handler with
//! [`PluginConn::call`]; while it waits for a reply, pings are answered and
//! host calls are queued.

use std::collections::{HashSet, VecDeque};

use crate::call::{
    Assembled, Assembler, ChannelIds, Response, Side, frames, parse_request, request_payload,
};
use crate::conn::{ConnError, ConnReader, ConnWriter, OsHandle};
use crate::{Control, Frame, PROTOCOL_VERSION, ProtocolError, flags};

/// What the host sent.
#[derive(Debug)]
pub enum Incoming {
    /// A call of one of the plugin's exports (`guest.run-action`).
    Call {
        /// Channel to reply on.
        channel: u32,
        /// Function name.
        name: String,
        /// Encoded arguments.
        args: Vec<u8>,
    },
    /// Finish within the grace period and exit.
    Shutdown,
}

/// The handshake's outcome, as the host sent it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelloInfo {
    /// The host's API version.
    pub api: String,
    /// Granted capabilities.
    pub granted: Vec<String>,
}

/// A connected plugin.
#[derive(Debug)]
pub struct PluginConn {
    reader: ConnReader,
    writer: ConnWriter,
    ids: ChannelIds,
    asm: Assembler,
    pending: HashSet<u32>,
    queue: VecDeque<Incoming>,
    /// From the host's hello.
    pub hello: HelloInfo,
}

/// The environment variable naming the inherited descriptor (Unix) or
/// handles (Windows): `<prefix>_RPC_FD` / `<prefix>_RPC_HANDLES`.
pub fn env_var(prefix: &str) -> String {
    if cfg!(windows) {
        format!("{prefix}{}", crate::RPC_HANDLES_ENV_SUFFIX)
    } else {
        format!("{prefix}{}", crate::RPC_FD_ENV_SUFFIX)
    }
}

impl PluginConn {
    /// Adopts the inherited channel named by `<env_prefix>_RPC_FD` (Unix)
    /// or `<env_prefix>_RPC_HANDLES` (Windows) and answers the host's
    /// hello. `api` is the WIT version the plugin was built for, `sdk` its
    /// SDK and version (`rust/0.1.0`).
    pub fn from_env(env_prefix: &str, api: &str, sdk: &str) -> Result<Self, ConnError> {
        let (r, w) = adopt_from_env(env_prefix)?;
        Self::handshake(r, w, api, sdk)
    }

    /// Answers the host's hello on an already adopted channel.
    pub fn handshake(
        mut reader: ConnReader,
        mut writer: ConnWriter,
        api: &str,
        sdk: &str,
    ) -> Result<Self, ConnError> {
        let rx = reader.recv()?;
        if rx.frame.channel != 0 || rx.frame.flags != 0 {
            return Err(ProtocolError::BadControl("expected hello").into());
        }
        let Control::Hello {
            protocol,
            api: host_api,
            granted,
            nonce,
        } = Control::decode(&rx.frame.payload)?
        else {
            return Err(ProtocolError::BadControl("expected hello").into());
        };
        if protocol != PROTOCOL_VERSION {
            return Err(ProtocolError::Version {
                ours: PROTOCOL_VERSION,
                theirs: protocol,
            }
            .into());
        }
        let ready = Control::Ready {
            protocol: PROTOCOL_VERSION,
            api: api.to_owned(),
            sdk: sdk.to_owned(),
            nonce,
        };
        writer.send(&control_frame(&ready))?;
        Ok(Self {
            reader,
            writer,
            ids: ChannelIds::new(Side::Plugin),
            asm: Assembler::new(Side::Host),
            pending: HashSet::new(),
            queue: VecDeque::new(),
            hello: HelloInfo {
                api: host_api,
                granted,
            },
        })
    }

    /// Waits for the next host call (or shutdown), answering pings.
    pub fn next_incoming(&mut self) -> Result<Incoming, ConnError> {
        loop {
            if let Some(i) = self.queue.pop_front() {
                return Ok(i);
            }
            if let Some((_, reply)) = self.pump()? {
                // A reply nobody waits for cannot happen: `pending` is only
                // filled inside `call`, which consumes its reply.
                drop(reply);
            }
        }
    }

    /// Answers a host call.
    pub fn reply(&mut self, channel: u32, response: &Response) -> Result<(), ConnError> {
        for f in frames(channel, 0, &response.payload(), false) {
            self.writer.send(&f)?;
        }
        Ok(())
    }

    /// Calls a host function and waits for its response (and the
    /// descriptor of a `HANDLE` reply, Unix).
    pub fn call(
        &mut self,
        name: &str,
        args: &[u8],
    ) -> Result<(Response, Option<OsHandle>), ConnError> {
        let ch = self
            .ids
            .next_id()
            .ok_or(ConnError::Protocol(ProtocolError::BadControl(
                "channel ids used up",
            )))?;
        for f in frames(ch, flags::OPEN, &request_payload(name, args), false) {
            self.writer.send(&f)?;
        }
        self.pending.insert(ch);
        loop {
            if let Some((got, reply)) = self.pump()?
                && got == ch
            {
                return Ok(reply);
            }
        }
    }

    /// Reads one frame and acts on it; returns a completed reply.
    #[allow(clippy::type_complexity)]
    fn pump(&mut self) -> Result<Option<(u32, (Response, Option<OsHandle>))>, ConnError> {
        let rx = self.reader.recv()?;
        if rx.frame.channel == 0 {
            if rx.frame.flags != 0 {
                return Err(ProtocolError::BadFlags(rx.frame.flags).into());
            }
            match Control::decode(&rx.frame.payload)? {
                Control::Ping(v) => self.writer.send(&control_frame(&Control::Pong(v)))?,
                Control::Shutdown => self.queue.push_back(Incoming::Shutdown),
                Control::Cancel(ch) => self
                    .queue
                    .retain(|i| !matches!(i, Incoming::Call { channel, .. } if *channel == ch)),
                _ => return Err(ProtocolError::BadControl("unexpected control message").into()),
            }
            return Ok(None);
        }
        let pending = &self.pending;
        let mut handle = rx.handle;
        match self.asm.push(rx.frame, |c| pending.contains(&c))? {
            Assembled::Partial => Ok(None),
            Assembled::Reset(ch) => {
                if self.pending.remove(&ch) {
                    return Ok(Some((
                        ch,
                        (Response::Failed("call reset by the host".into()), None),
                    )));
                }
                self.queue
                    .retain(|i| !matches!(i, Incoming::Call { channel, .. } if *channel == ch));
                Ok(None)
            }
            Assembled::Message(m) if m.request => {
                let (name, args) = parse_request(&m.payload)
                    .map_err(|_| ProtocolError::BadControl("malformed request"))?;
                self.queue.push_back(Incoming::Call {
                    channel: m.channel,
                    name,
                    args: args.to_vec(),
                });
                Ok(None)
            }
            Assembled::Message(m) => {
                self.pending.remove(&m.channel);
                let resp = Response::parse(&m.payload)
                    .map_err(|_| ProtocolError::BadControl("malformed response"))?;
                Ok(Some((m.channel, (resp, handle.take()))))
            }
        }
    }
}

/// Adopts the inherited channel named by the environment without the
/// handshake (the SDKs and protocol tests).
pub fn adopt_from_env(env_prefix: &str) -> Result<(ConnReader, ConnWriter), ConnError> {
    let var = env_var(env_prefix);
    let value = std::env::var(&var).map_err(|_| {
        ConnError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("{var} is not set: not started by the host"),
        ))
    })?;
    adopt(&value)
}

/// A control frame.
pub fn control_frame(c: &Control) -> Frame {
    Frame {
        channel: 0,
        flags: 0,
        payload: c.encode(),
    }
}

#[cfg(unix)]
fn adopt(value: &str) -> Result<(ConnReader, ConnWriter), ConnError> {
    let fd: i32 = value
        .parse()
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "bad descriptor"))?;
    let s = crate::sys::adopt_socket(fd)?;
    Ok(crate::conn::from_socket(s)?)
}

#[cfg(windows)]
fn adopt(value: &str) -> Result<(ConnReader, ConnWriter), ConnError> {
    let bad = || std::io::Error::new(std::io::ErrorKind::InvalidInput, "bad handles");
    let (r, w) = value.split_once(',').ok_or_else(bad)?;
    let r: u64 = r.parse().map_err(|_| bad())?;
    let w: u64 = w.parse().map_err(|_| bad())?;
    let (r, w) = crate::sys::adopt_pipes(r, w)?;
    Ok(crate::conn::from_streams(r, w))
}

#[cfg(not(any(unix, windows)))]
fn adopt(_: &str) -> Result<(ConnReader, ConnWriter), ConnError> {
    Err(ConnError::Io(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "no service plugins on this platform",
    )))
}
