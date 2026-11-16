//! The plugin side of the channel: what a service plugin (and the Rust
//! SDK's service runtime) uses. The plugin's own code is single-threaded:
//! it waits for the next host call with [`PluginConn::next_incoming`],
//! answers it with [`PluginConn::reply`], and may call the host from inside
//! a handler with [`PluginConn::call`]; while it waits for a reply, host
//! calls are queued. A reader thread started at the handshake reads every
//! frame and answers pings itself (WIRE.md 3.2: "also while it is busy with
//! a call"), so a handler that computes for longer than the ping deadline
//! without touching the channel does not get the plugin killed.

use std::collections::{HashSet, VecDeque};
use std::sync::mpsc::{Receiver, sync_channel};
use std::sync::{Arc, Mutex};

use crate::call::{
    Assembled, Assembler, ChannelIds, Response, Side, frames, parse_request, request_payload,
};
use crate::conn::{ConnError, ConnReader, ConnWriter, OsHandle, Received};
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
    /// Frames from the reader thread (pings already answered there).
    frames: Receiver<Result<Received, ConnError>>,
    writer: Arc<Mutex<ConnWriter>>,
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
        let writer = Arc::new(Mutex::new(writer));
        let frames = spawn_reader(reader, writer.clone())?;
        Ok(Self {
            frames,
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
            self.send(&f)?;
        }
        Ok(())
    }

    fn send(&self, f: &Frame) -> Result<(), ConnError> {
        self.writer.lock().map_err(|_| ConnError::Closed)?.send(f)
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
            self.send(&f)?;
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
        let rx = self.frames.recv().map_err(|_| ConnError::Closed)??;
        if rx.frame.channel == 0 {
            if rx.frame.flags != 0 {
                return Err(ProtocolError::BadFlags(rx.frame.flags).into());
            }
            match Control::decode(&rx.frame.payload)? {
                Control::Ping(v) => self.send(&control_frame(&Control::Pong(v)))?,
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

/// Starts the thread that reads the channel: it answers pings at once
/// and hands every other frame (and the first error, after which it ends)
/// to the plugin's thread. The queue is bounded, so a plugin that stops
/// taking frames stops the reading too (the host's own limits apply).
fn spawn_reader(
    mut reader: ConnReader,
    writer: Arc<Mutex<ConnWriter>>,
) -> Result<Receiver<Result<Received, ConnError>>, ConnError> {
    let (tx, rx) = sync_channel(256);
    std::thread::Builder::new()
        .name("rpc-reader".into())
        .spawn(move || {
            loop {
                let r = reader.recv();
                if let Ok(got) = &r
                    && got.frame.channel == 0
                    && got.frame.flags == 0
                    && let Ok(Control::Ping(v)) = Control::decode(&got.frame.payload)
                {
                    let sent = writer
                        .lock()
                        .map_err(|_| ConnError::Closed)
                        .and_then(|mut w| w.send(&control_frame(&Control::Pong(v))));
                    if let Err(e) = sent {
                        let _ = tx.send(Err(e));
                        return;
                    }
                    continue;
                }
                let end = r.is_err();
                if tx.send(r).is_err() || end {
                    return;
                }
            }
        })?;
    Ok(rx)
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
