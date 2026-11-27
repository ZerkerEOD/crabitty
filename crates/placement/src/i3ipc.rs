//! The IPC of sway and i3: the frame, the replies and events that are
//! read, and the commands that are written. Nothing here opens a socket.
//!
//! Sources, read 2026-11-26: sway-ipc(7) and sway(5) as of sway 1.12
//! (<https://man.archlinux.org/man/sway-ipc.7.en>,
//! <https://man.archlinux.org/man/sway.5.en>), i3's IPC page
//! (<https://i3wm.org/docs/ipc.html>) and user's guide
//! (<https://i3wm.org/docs/userguide.html>).
//!
//! - A frame is the six bytes `i3-ipc`, the payload's length and the
//!   message type, both 32-bit integers in native byte order, then the
//!   payload (sway-ipc(7), "MESSAGE AND REPLY FORMAT"; i3: "the integers
//!   are not converted, so they are in native byte order").
//! - A reply has the type of its request; an event has the highest bit
//!   of its type set (i3: "the highest bit of the message type set to 1
//!   to indicate an event reply"; sway lists event types from
//!   `0x80000000`).
//! - The types used: `RUN_COMMAND` 0, `SUBSCRIBE` 2, `GET_TREE` 4,
//!   `GET_VERSION` 7; the window event is `0x80000003`.
//!
//! What is read is bounded as every reply is (see [`crate::reply`]): at
//! most [`MAX_REPLY_BYTES`] per frame and [`MAX_DEPTH`](crate::MAX_DEPTH) levels of
//! nesting. Of the tree, only the windows of one process (sway: the
//! node's `pid`; i3: the node's X11 `window`) are kept; a text value is
//! kept only while it is a name [`name_ok`] accepts, so a title with a
//! space or any other character outside that set is never stored.

use std::cell::Cell;
use std::fmt;

use serde::de::{
    Deserialize, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor,
};

use crate::names::name_ok;
use crate::reply::{MAX_OURS, MAX_PIXELS, MAX_TEXT_BYTES, within_bounds};
use crate::{Facts, MAX_REPLY_BYTES, PlaceError, Version, Workspace};

/// The bytes every frame starts with.
pub const MAGIC: &[u8; 6] = b"i3-ipc";

/// The length of a frame's header: the magic, the length, the type.
pub const HEADER_BYTES: usize = 14;

/// The bit of a message type that marks an event.
pub const EVENT_BIT: u32 = 0x8000_0000;

/// The type of the window event.
pub const WINDOW_EVENT: u32 = EVENT_BIT | 3;

/// The most nodes a tree may hold.
pub const MAX_NODES: usize = 16_384;

/// The most results a command's reply may hold.
pub const MAX_RESULTS: usize = 16;

/// The messages this crate sends; no other type is ever written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Message {
    /// `RUN_COMMAND`: the payload is a command.
    RunCommand,
    /// `SUBSCRIBE`: the payload is a JSON list of event names.
    Subscribe,
    /// `GET_TREE`: no payload.
    GetTree,
    /// `GET_VERSION`: no payload.
    GetVersion,
}

impl Message {
    /// The message's type number.
    #[must_use]
    pub const fn code(self) -> u32 {
        match self {
            Self::RunCommand => 0,
            Self::Subscribe => 2,
            Self::GetTree => 4,
            Self::GetVersion => 7,
        }
    }
}

/// One message as it is written: header, then `payload`. `None` for a
/// payload whose length does not fit the header (no payload this crate
/// builds comes near it).
#[must_use]
pub fn frame(message: Message, payload: &[u8]) -> Option<Vec<u8>> {
    let len = u32::try_from(payload.len()).ok()?;
    let mut out = Vec::with_capacity(HEADER_BYTES + payload.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&len.to_ne_bytes());
    out.extend_from_slice(&message.code().to_ne_bytes());
    out.extend_from_slice(payload);
    Some(out)
}

/// One frame that was read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    /// Its type: a reply's type is its request's, an event's has
    /// [`EVENT_BIT`] set.
    pub kind: u32,
    /// What followed the header.
    pub payload: Vec<u8>,
}

impl Frame {
    /// Whether this frame is an event.
    #[must_use]
    pub const fn is_event(&self) -> bool {
        self.kind & EVENT_BIT != 0
    }
}

/// Cuts a stream of bytes into frames. A header with the wrong magic, or
/// that announces more than [`MAX_REPLY_BYTES`], ends the stream: nothing
/// after it can be trusted to start a frame.
#[derive(Debug, Default)]
pub struct Frames {
    buf: Vec<u8>,
}

impl Frames {
    /// Adds bytes that were read. Call [`Frames::pop`] until it gives
    /// `None` before feeding more, so at most one frame is held.
    pub fn feed(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// The next whole frame, if one has arrived.
    ///
    /// # Errors
    ///
    /// [`PlaceError::Malformed`] for a wrong magic,
    /// [`PlaceError::TooLarge`] for a length over the cap.
    pub fn pop(&mut self) -> Result<Option<Frame>, PlaceError> {
        let have = self.buf.len().min(MAGIC.len());
        if self.buf[..have] != MAGIC[..have] {
            return Err(PlaceError::Malformed);
        }
        if self.buf.len() < HEADER_BYTES {
            return Ok(None);
        }
        let word = |at: usize| {
            let mut w = [0u8; 4];
            w.copy_from_slice(&self.buf[at..at + 4]);
            u32::from_ne_bytes(w)
        };
        let len = usize::try_from(word(6)).map_err(|_| PlaceError::TooLarge)?;
        if len > MAX_REPLY_BYTES {
            return Err(PlaceError::TooLarge);
        }
        let kind = word(10);
        if self.buf.len() < HEADER_BYTES + len {
            return Ok(None);
        }
        let payload = self.buf[HEADER_BYTES..HEADER_BYTES + len].to_vec();
        self.buf.drain(..HEADER_BYTES + len);
        Ok(Some(Frame { kind, payload }))
    }

    /// Whether part of a frame is held.
    #[must_use]
    pub fn partial(&self) -> bool {
        !self.buf.is_empty()
    }
}

fn check(bytes: &[u8]) -> Result<(), PlaceError> {
    if bytes.len() > MAX_REPLY_BYTES {
        return Err(PlaceError::TooLarge);
    }
    if !within_bounds(bytes) {
        return Err(PlaceError::Malformed);
    }
    Ok(())
}

// ------------------------------------------------------------- values

/// A name of a value that is looked at.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Key {
    Id,
    Name,
    Type,
    Pid,
    Window,
    AppId,
    Rect,
    Floating,
    Nodes,
    FloatingNodes,
    Change,
    Container,
    Success,
    Major,
    Minor,
    Patch,
    X,
    Y,
    Width,
    Height,
    Other,
}

impl<'de> Deserialize<'de> for Key {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl Visitor<'_> for V {
            type Value = Key;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a name")
            }
            fn visit_str<E>(self, s: &str) -> Result<Key, E> {
                Ok(match s {
                    "id" => Key::Id,
                    "name" => Key::Name,
                    "type" => Key::Type,
                    "pid" => Key::Pid,
                    "window" => Key::Window,
                    "app_id" => Key::AppId,
                    "rect" => Key::Rect,
                    "floating" => Key::Floating,
                    "nodes" => Key::Nodes,
                    "floating_nodes" => Key::FloatingNodes,
                    "change" => Key::Change,
                    "container" => Key::Container,
                    "success" => Key::Success,
                    "major" => Key::Major,
                    "minor" => Key::Minor,
                    "patch" => Key::Patch,
                    "x" => Key::X,
                    "y" => Key::Y,
                    "width" => Key::Width,
                    "height" => Key::Height,
                    _ => Key::Other,
                })
            }
        }
        d.deserialize_str(V)
    }
}

/// A plain value, reduced to what can be used. A text is kept only when
/// it is a name [`name_ok`] accepts; anything else is `Other`, and what it
/// held was skipped.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum Val {
    #[default]
    Other,
    Bool(bool),
    Int(i64),
    Text(String),
}

impl Val {
    fn int(&self) -> Option<i64> {
        match self {
            Self::Int(n) => Some(*n),
            _ => None,
        }
    }

    fn text(&self) -> Option<&str> {
        match self {
            Self::Text(s) => Some(s),
            _ => None,
        }
    }

    fn is(&self, word: &str) -> bool {
        self.text() == Some(word)
    }
}

struct ValVisitor;

impl<'de> Visitor<'de> for ValVisitor {
    type Value = Val;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any value")
    }

    fn visit_bool<E>(self, v: bool) -> Result<Val, E> {
        Ok(Val::Bool(v))
    }

    fn visit_i64<E>(self, v: i64) -> Result<Val, E> {
        Ok(Val::Int(v))
    }

    fn visit_u64<E>(self, v: u64) -> Result<Val, E> {
        Ok(i64::try_from(v).map_or(Val::Other, Val::Int))
    }

    fn visit_f64<E>(self, v: f64) -> Result<Val, E> {
        Ok(if v.is_finite() && v.fract() == 0.0 && v.abs() < 9.0e15 {
            Val::Int(v as i64)
        } else {
            Val::Other
        })
    }

    fn visit_str<E>(self, v: &str) -> Result<Val, E> {
        Ok(if v.len() <= MAX_TEXT_BYTES && name_ok(v) {
            Val::Text(v.to_owned())
        } else {
            Val::Other
        })
    }

    fn visit_unit<E>(self) -> Result<Val, E> {
        Ok(Val::Other)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Val, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(Val::Other)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Val, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(Val::Other)
    }
}

impl<'de> Deserialize<'de> for Val {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(ValVisitor)
    }
}

/// A node's `name` as it is: any text up to [`MAX_TEXT_BYTES`]. A view's
/// name is its title, which is kept only to tell this process's windows
/// apart; the checked [`Val`] of the same text serves workspaces and
/// outputs.
struct NameText(Option<String>);

impl<'de> Deserialize<'de> for NameText {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = NameText;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any value")
            }
            fn visit_str<E>(self, v: &str) -> Result<NameText, E> {
                Ok(NameText((v.len() <= MAX_TEXT_BYTES).then(|| v.to_owned())))
            }
            fn visit_bool<E>(self, _: bool) -> Result<NameText, E> {
                Ok(NameText(None))
            }
            fn visit_i64<E>(self, _: i64) -> Result<NameText, E> {
                Ok(NameText(None))
            }
            fn visit_u64<E>(self, _: u64) -> Result<NameText, E> {
                Ok(NameText(None))
            }
            fn visit_f64<E>(self, _: f64) -> Result<NameText, E> {
                Ok(NameText(None))
            }
            fn visit_unit<E>(self) -> Result<NameText, E> {
                Ok(NameText(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<NameText, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(NameText(None))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<NameText, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(NameText(None))
            }
        }
        d.deserialize_any(V)
    }
}

/// A node's `rect`: `x`, `y`, `width`, `height`. A value that is not an
/// object, or misses one of the four whole numbers, is `None`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rect {
    x: i64,
    y: i64,
    width: i64,
    height: i64,
}

struct MaybeRect(Option<Rect>);

impl<'de> Deserialize<'de> for MaybeRect {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = MaybeRect;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a rectangle")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<MaybeRect, A::Error> {
                let (mut x, mut y, mut w, mut h) = (None, None, None, None);
                while let Some(key) = map.next_key::<Key>()? {
                    let slot = match key {
                        Key::X => &mut x,
                        Key::Y => &mut y,
                        Key::Width => &mut w,
                        Key::Height => &mut h,
                        _ => {
                            map.next_value::<IgnoredAny>()?;
                            continue;
                        }
                    };
                    *slot = map.next_value::<Val>()?.int();
                }
                Ok(MaybeRect(match (x, y, w, h) {
                    (Some(x), Some(y), Some(width), Some(height)) => Some(Rect {
                        x,
                        y,
                        width,
                        height,
                    }),
                    _ => None,
                }))
            }
            fn visit_bool<E>(self, _: bool) -> Result<MaybeRect, E> {
                Ok(MaybeRect(None))
            }
            fn visit_i64<E>(self, _: i64) -> Result<MaybeRect, E> {
                Ok(MaybeRect(None))
            }
            fn visit_u64<E>(self, _: u64) -> Result<MaybeRect, E> {
                Ok(MaybeRect(None))
            }
            fn visit_f64<E>(self, _: f64) -> Result<MaybeRect, E> {
                Ok(MaybeRect(None))
            }
            fn visit_str<E>(self, _: &str) -> Result<MaybeRect, E> {
                Ok(MaybeRect(None))
            }
            fn visit_unit<E>(self) -> Result<MaybeRect, E> {
                Ok(MaybeRect(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<MaybeRect, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(MaybeRect(None))
            }
        }
        d.deserialize_any(V)
    }
}

// --------------------------------------------------------------- tree

/// Which windows are this process's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Owner {
    /// sway: the node's `pid` is this process id.
    Pid(u32),
    /// i3: the node's `window` is this X11 window id. i3's tree carries
    /// no process id.
    Window(u32),
}

impl Owner {
    fn owns(self, pid: &Val, window: &Val) -> bool {
        match self {
            Self::Pid(p) => pid.int() == Some(i64::from(p)),
            Self::Window(w) => w != 0 && window.int() == Some(i64::from(w)),
        }
    }
}

/// One window of this process in the tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct View {
    /// The container's id, for the `con_id` criterion.
    pub id: u64,
    /// The output (monitor) it is on, by name.
    pub output: Option<String>,
    /// Where it is.
    pub facts: Facts,
    /// Its title (sway: the view's `name`), when at most
    /// [`MAX_TEXT_BYTES`] long. Only compared, never sent or logged.
    pub title: Option<String>,
}

/// A part that the node's ancestors fill in. Keys of an object can come
/// in any order, so a node's children may be read before its own name
/// and type.
#[derive(Clone, Debug)]
enum Slot<T> {
    Unset,
    Set(Option<T>),
}

impl<T> Slot<T> {
    fn fill(&mut self, value: impl FnOnce() -> Option<T>) {
        if matches!(self, Self::Unset) {
            *self = Self::Set(value());
        }
    }

    fn get(self) -> Option<T> {
        match self {
            Self::Unset => None,
            Self::Set(v) => v,
        }
    }
}

#[derive(Clone, Debug)]
struct Found {
    id: u64,
    workspace: Slot<Workspace>,
    output: Slot<String>,
    floating: bool,
    rect: Option<Rect>,
    title: Option<String>,
}

struct Ctx {
    owner: Owner,
    nodes: Cell<usize>,
}

fn push_all(into: &mut Vec<Found>, from: Vec<Found>, floating: bool) {
    for mut f in from {
        if into.len() >= MAX_OURS {
            break;
        }
        f.floating |= floating;
        into.push(f);
    }
}

/// A workspace as the tree names it. The scratchpad (`__i3_scratch`) and
/// any other name that starts with `__` is no workspace a window can be
/// sent to. A name made of decimal digits is also the workspace's
/// number.
#[must_use]
pub fn workspace_of(name: &str) -> Option<Workspace> {
    if !name_ok(name) || name.starts_with("__") {
        return None;
    }
    let number = name
        .parse::<i32>()
        .ok()
        .filter(|n| *n >= 1 && n.to_string() == name);
    Some(Workspace {
        name: name.to_owned(),
        number,
    })
}

/// Whether a node's `floating` or `type` says it floats.
fn floats(ty: &Val, floating: &Val) -> Option<bool> {
    if ty.is("floating_con") || floating.is("user_on") || floating.is("auto_on") {
        Some(true)
    } else if ty.is("con") || floating.is("user_off") || floating.is("auto_off") {
        Some(false)
    } else {
        None
    }
}

struct NodeSeed<'a> {
    ctx: &'a Ctx,
}

impl<'de> DeserializeSeed<'de> for NodeSeed<'_> {
    type Value = Vec<Found>;

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Vec<Found>, D::Error> {
        d.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for NodeSeed<'_> {
    type Value = Vec<Found>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a node")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Vec<Found>, A::Error> {
        let seen = self.ctx.nodes.get() + 1;
        self.ctx.nodes.set(seen);
        if seen > MAX_NODES {
            return Err(serde::de::Error::custom("too many nodes"));
        }
        let mut found = Vec::new();
        let (mut id, mut name, mut ty, mut pid, mut window, mut floating) = (
            Val::Other,
            Val::Other,
            Val::Other,
            Val::Other,
            Val::Other,
            Val::Other,
        );
        let mut rect = None;
        let mut title = None;
        while let Some(key) = map.next_key::<Key>()? {
            match key {
                Key::Nodes | Key::FloatingNodes => {
                    let kids = map.next_value_seed(ListSeed { ctx: self.ctx })?;
                    push_all(&mut found, kids, key == Key::FloatingNodes);
                }
                Key::Id => id = map.next_value()?,
                Key::Name => {
                    title = map.next_value::<NameText>()?.0;
                    name = match &title {
                        Some(t) if name_ok(t) => Val::Text(t.clone()),
                        _ => Val::Other,
                    };
                }
                Key::Type => ty = map.next_value()?,
                Key::Pid => pid = map.next_value()?,
                Key::Window => window = map.next_value()?,
                Key::Floating => floating = map.next_value()?,
                Key::Rect => rect = map.next_value::<MaybeRect>()?.0,
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        if self.ctx.owner.owns(&pid, &window)
            && let Some(id) = id.int().and_then(|n| u64::try_from(n).ok())
            && id != 0
            && found.len() < MAX_OURS
        {
            found.push(Found {
                id,
                workspace: Slot::Unset,
                output: Slot::Unset,
                floating: floats(&ty, &floating) == Some(true),
                rect,
                title,
            });
        }
        if ty.is("workspace") {
            for f in &mut found {
                f.workspace.fill(|| name.text().and_then(workspace_of));
            }
        } else if ty.is("output") {
            for f in &mut found {
                f.output.fill(|| {
                    name.text()
                        .filter(|n| !n.starts_with("__"))
                        .map(str::to_owned)
                });
            }
        }
        Ok(found)
    }
}

struct ListSeed<'a> {
    ctx: &'a Ctx,
}

impl<'de> DeserializeSeed<'de> for ListSeed<'_> {
    type Value = Vec<Found>;

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Vec<Found>, D::Error> {
        d.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for ListSeed<'_> {
    type Value = Vec<Found>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a list of nodes")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<Found>, A::Error> {
        let mut out = Vec::new();
        while let Some(kids) = seq.next_element_seed(NodeSeed { ctx: self.ctx })? {
            push_all(&mut out, kids, false);
        }
        Ok(out)
    }
}

fn pixels(n: i64) -> Option<u32> {
    u32::try_from(n)
        .ok()
        .filter(|n| (1..=MAX_PIXELS).contains(n))
}

/// This process's windows in a `GET_TREE` reply, with the workspace and
/// the output each is on (its ancestors), whether it floats (its `type`
/// or `floating`, or a place under some ancestor's `floating_nodes`), and
/// for a floating window its `rect`. Everything else is dropped here.
///
/// # Errors
///
/// [`PlaceError::TooLarge`] for a reply over the size limit,
/// [`PlaceError::Malformed`] for one that is nested too deep, holds more
/// than [`MAX_NODES`] nodes, or is not a node whose `nodes` and
/// `floating_nodes` are lists of nodes.
pub fn tree(bytes: &[u8], owner: Owner) -> Result<Vec<View>, PlaceError> {
    check(bytes)?;
    let ctx = Ctx {
        owner,
        nodes: Cell::new(0),
    };
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let found = NodeSeed { ctx: &ctx }
        .deserialize(&mut de)
        .map_err(|_| PlaceError::Malformed)?;
    de.end().map_err(|_| PlaceError::Malformed)?;
    let mut out: Vec<View> = Vec::new();
    for f in found {
        if out.iter().any(|v| v.id == f.id) {
            continue;
        }
        let position = f
            .rect
            .and_then(|r| i32::try_from(r.x).ok().zip(i32::try_from(r.y).ok()));
        let size = f.rect.and_then(|r| pixels(r.width).zip(pixels(r.height)));
        out.push(View {
            title: f.title,
            id: f.id,
            output: f.output.get(),
            facts: Facts {
                workspace: f.workspace.get(),
                floating: Some(f.floating),
                position: position.filter(|_| f.floating),
                size: size.filter(|_| f.floating),
                state: None,
            },
        });
    }
    Ok(out)
}

// ------------------------------------------------------------- events

/// What a window event says changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowChange {
    /// `new`: a window appeared.
    New,
    /// `close`: a window closed.
    Close,
    /// `move`: a window moved, maybe to another workspace.
    Move,
    /// `floating`: a window started or stopped floating.
    Floating,
    /// Any other change; nothing is done with it.
    Other,
}

/// A window event, reduced to what is used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowEvent {
    /// What changed.
    pub change: WindowChange,
    /// The container's id.
    pub id: Option<u64>,
    /// The container is this process's (by [`Owner`]).
    pub ours: bool,
    /// The container's `app_id` is the one asked about (always `true`
    /// when none was asked about).
    pub app: bool,
    /// Whether it floats, when the container says.
    pub floating: Option<bool>,
}

struct Container {
    id: Option<u64>,
    ours: bool,
    app: bool,
    floating: Option<bool>,
}

struct ContainerSeed<'a> {
    owner: Owner,
    app_id: Option<&'a str>,
}

impl<'de> DeserializeSeed<'de> for ContainerSeed<'_> {
    type Value = Container;

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Container, D::Error> {
        d.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for ContainerSeed<'_> {
    type Value = Container;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a container")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Container, A::Error> {
        let (mut id, mut ty, mut pid, mut window, mut floating, mut app_id) = (
            Val::Other,
            Val::Other,
            Val::Other,
            Val::Other,
            Val::Other,
            Val::Other,
        );
        while let Some(key) = map.next_key::<Key>()? {
            let slot = match key {
                Key::Id => &mut id,
                Key::Type => &mut ty,
                Key::Pid => &mut pid,
                Key::Window => &mut window,
                Key::Floating => &mut floating,
                Key::AppId => &mut app_id,
                _ => {
                    map.next_value::<IgnoredAny>()?;
                    continue;
                }
            };
            *slot = map.next_value()?;
        }
        Ok(Container {
            id: id
                .int()
                .and_then(|n| u64::try_from(n).ok())
                .filter(|n| *n != 0),
            ours: self.owner.owns(&pid, &window),
            app: self.app_id.is_none_or(|want| app_id.is(want)),
            floating: floats(&ty, &floating),
        })
    }
}

struct EventSeed<'a> {
    owner: Owner,
    app_id: Option<&'a str>,
}

impl<'de> Visitor<'de> for EventSeed<'_> {
    type Value = WindowEvent;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a window event")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<WindowEvent, A::Error> {
        let mut change = Val::Other;
        let mut container = None;
        while let Some(key) = map.next_key::<Key>()? {
            match key {
                Key::Change => change = map.next_value()?,
                Key::Container => {
                    container = Some(map.next_value_seed(ContainerSeed {
                        owner: self.owner,
                        app_id: self.app_id,
                    })?);
                }
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        let container = container.ok_or_else(|| serde::de::Error::custom("no container"))?;
        let change = match change.text() {
            Some("new") => WindowChange::New,
            Some("close") => WindowChange::Close,
            Some("move") => WindowChange::Move,
            Some("floating") => WindowChange::Floating,
            _ => WindowChange::Other,
        };
        Ok(WindowEvent {
            change,
            id: container.id,
            ours: container.ours,
            app: container.app,
            floating: container.floating,
        })
    }
}

/// Reads the payload of a window event: `change` and `container`.
/// `app_id`: the application id the container's `app_id` is compared
/// with (sway), or `None` (i3, whose containers carry none).
///
/// # Errors
///
/// As [`tree`]; also [`PlaceError::Malformed`] when `container` is
/// missing or not an object.
pub fn window_event(
    bytes: &[u8],
    owner: Owner,
    app_id: Option<&str>,
) -> Result<WindowEvent, PlaceError> {
    check(bytes)?;
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let event = de
        .deserialize_map(EventSeed { owner, app_id })
        .map_err(|_| PlaceError::Malformed)?;
    de.end().map_err(|_| PlaceError::Malformed)?;
    Ok(event)
}

// ------------------------------------------------------------ replies

/// One object's `success`, or `None` when it has none that is a boolean.
struct Success(Option<bool>);

impl<'de> Deserialize<'de> for Success {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Success;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Success, A::Error> {
                let mut success = None;
                while let Some(key) = map.next_key::<Key>()? {
                    if key == Key::Success {
                        success = match map.next_value::<Val>()? {
                            Val::Bool(b) => Some(b),
                            _ => None,
                        };
                    } else {
                        // `error` and `parse_error` are not read: a
                        // refusal is a refusal, and its text is not kept.
                        map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(Success(success))
            }
        }
        d.deserialize_map(V)
    }
}

/// Reads the reply to `RUN_COMMAND`: a list with one object per command,
/// each with `success`.
///
/// # Errors
///
/// [`PlaceError::Refused`] when a command did not succeed;
/// [`PlaceError::Malformed`] for an empty list, more than
/// [`MAX_RESULTS`] results, or a result without a boolean `success`;
/// as [`tree`] for the bounds.
pub fn command_reply(bytes: &[u8]) -> Result<(), PlaceError> {
    check(bytes)?;
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let results: Vec<Success> = {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Vec<Success>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a list of results")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<Success>, A::Error> {
                let mut out = Vec::new();
                while let Some(s) = seq.next_element::<Success>()? {
                    if out.len() >= MAX_RESULTS {
                        return Err(serde::de::Error::custom("too many results"));
                    }
                    out.push(s);
                }
                Ok(out)
            }
        }
        de.deserialize_seq(V).map_err(|_| PlaceError::Malformed)?
    };
    de.end().map_err(|_| PlaceError::Malformed)?;
    if results.is_empty() || results.iter().any(|s| s.0.is_none()) {
        return Err(PlaceError::Malformed);
    }
    if results.iter().all(|s| s.0 == Some(true)) {
        Ok(())
    } else {
        Err(PlaceError::Refused)
    }
}

/// Reads the reply to `SUBSCRIBE`: one object with `success`.
///
/// # Errors
///
/// [`PlaceError::Refused`] for `false`, [`PlaceError::Malformed`] for
/// anything else that is not `true`.
pub fn subscribe_reply(bytes: &[u8]) -> Result<(), PlaceError> {
    check(bytes)?;
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let s = Success::deserialize(&mut de).map_err(|_| PlaceError::Malformed)?;
    de.end().map_err(|_| PlaceError::Malformed)?;
    match s.0 {
        Some(true) => Ok(()),
        Some(false) => Err(PlaceError::Refused),
        None => Err(PlaceError::Malformed),
    }
}

/// Reads the reply to `GET_VERSION`: the whole numbers `major`, `minor`
/// and `patch`.
///
/// # Errors
///
/// As [`tree`] for the bounds; [`PlaceError::Malformed`] when one of the
/// three is missing or not a number from 0 to 999999.
pub fn version_reply(bytes: &[u8]) -> Result<Version, PlaceError> {
    check(bytes)?;
    struct V;
    impl<'de> Visitor<'de> for V {
        type Value = [Option<i64>; 3];
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a version")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<[Option<i64>; 3], A::Error> {
            let mut out = [None; 3];
            while let Some(key) = map.next_key::<Key>()? {
                let at = match key {
                    Key::Major => 0,
                    Key::Minor => 1,
                    Key::Patch => 2,
                    _ => {
                        map.next_value::<IgnoredAny>()?;
                        continue;
                    }
                };
                out[at] = map.next_value::<Val>()?.int();
            }
            Ok(out)
        }
    }
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let [major, minor, patch] = de.deserialize_map(V).map_err(|_| PlaceError::Malformed)?;
    de.end().map_err(|_| PlaceError::Malformed)?;
    let part = |n: Option<i64>| {
        n.filter(|n| (0..=999_999).contains(n))
            .and_then(|n| u32::try_from(n).ok())
            .ok_or(PlaceError::Malformed)
    };
    Ok(Version {
        major: part(major)?,
        minor: part(minor)?,
        patch: part(patch)?,
    })
}

// ----------------------------------------------------------- commands

/// Whose command language a command is written in. The two differ only
/// in how a position is set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dialect {
    /// sway(5).
    Sway,
    /// i3's user's guide.
    I3,
}

/// Words that mean a workspace other than the one of that name in a
/// `move ... workspace` command (sway(5): `prev`, `next`,
/// `prev_on_output`, `next_on_output`, `back_and_forth`, `current`, and
/// the keyword `number`). Neither manual says whether quoting a word
/// makes it a name, so a workspace of such a name is not sent.
const WORKSPACE_WORDS: &[&str] = &[
    "next",
    "prev",
    "next_on_output",
    "prev_on_output",
    "back_and_forth",
    "current",
    "number",
];

/// Words that mean an output other than the one of that name in a
/// `move ... output` command (sway(5): `current`, `up`, `right`, `down`,
/// `left`; i3 adds `primary`, `nonprimary`, `next`).
const OUTPUT_WORDS: &[&str] = &[
    "current",
    "up",
    "right",
    "down",
    "left",
    "primary",
    "nonprimary",
    "next",
    "prev",
];

/// Whether `name` can be written as one quoted argument that both
/// managers read as that name: [`name_ok`] accepts it (so it holds no
/// quote, backslash, space, `;` or `,`), it does not start with `-` (an
/// option) or `__` (the managers' own containers), and it is not one of
/// `words`, in any case.
fn plain(name: &str, words: &[&str]) -> bool {
    name_ok(name)
        && !name.starts_with('-')
        && !name.starts_with("__")
        && !words.iter().any(|w| w.eq_ignore_ascii_case(name))
}

/// `name` in double quotes. Both manuals say a quoted argument may hold
/// spaces; neither documents an escape for sway (i3 documents a doubled
/// backslash before a quote in its configuration), so nothing is
/// escaped: a name that would need it is never quoted here. Only
/// [`workspace_arg`] and [`output_arg`] call this, after [`plain`].
fn quoted(name: &str) -> String {
    format!("\"{name}\"")
}

/// A workspace as the argument of `move container to workspace`, or
/// `None` when it may not be sent. The workspace is named by its name,
/// never with `number`: a name written as it is selects exactly that
/// workspace.
#[must_use]
pub fn workspace_arg(workspace: &Workspace) -> Option<String> {
    plain(&workspace.name, WORKSPACE_WORDS).then(|| quoted(&workspace.name))
}

/// An output's name as the argument of `move container to output`, or
/// `None` when it may not be sent.
#[must_use]
pub fn output_arg(name: &str) -> Option<String> {
    plain(name, OUTPUT_WORDS).then(|| quoted(name))
}

fn criteria(con: u64) -> String {
    format!("[con_id={con}]")
}

/// `[con_id=N] move container to workspace "NAME"`.
#[must_use]
pub fn move_to_workspace(con: u64, workspace: &Workspace) -> Option<String> {
    let arg = workspace_arg(workspace)?;
    Some(format!(
        "{} move container to workspace {arg}",
        criteria(con)
    ))
}

/// `[con_id=N] move container to output "NAME"`.
#[must_use]
pub fn move_to_output(con: u64, output: &str) -> Option<String> {
    let arg = output_arg(output)?;
    Some(format!("{} move container to output {arg}", criteria(con)))
}

/// `[con_id=N] floating enable`.
#[must_use]
pub fn floating_enable(con: u64) -> String {
    format!("{} floating enable", criteria(con))
}

/// Puts a floating container at `x`, `y`. sway: `move absolute position
/// X Y` (pixels when no unit is given, sway(5); the coordinates of the
/// tree's `rect` are absolute, sway-ipc(7)). i3: `move position X px Y
/// px`, the form of its user's guide.
#[must_use]
pub fn move_position(dialect: Dialect, con: u64, x: i32, y: i32) -> String {
    match dialect {
        Dialect::Sway => format!("{} move absolute position {x} {y}", criteria(con)),
        Dialect::I3 => format!("{} move position {x} px {y} px", criteria(con)),
    }
}

/// `[con_id=N] resize set width W px height H px`: both manuals give
/// this form, and the unit is written so no default is relied on.
#[must_use]
pub fn resize(con: u64, width: u32, height: u32) -> String {
    format!(
        "{} resize set width {width} px height {height} px",
        criteria(con)
    )
}

/// The payload of the one subscription: window events.
pub const SUBSCRIBE_WINDOW: &[u8] = br#"["window"]"#;

#[cfg(test)]
#[path = "i3ipc_tests.rs"]
mod tests;
