//! Reading a desktop's replies.
//!
//! A reply is input from outside. It is refused when it is longer than
//! [`MAX_REPLY_BYTES`](crate::MAX_REPLY_BYTES), nested deeper than
//! [`MAX_DEPTH`](crate::MAX_DEPTH), or not the documented shape at the
//! top. Inside, only a handful of named values are looked at; every other
//! value is skipped without being stored, so a title of another
//! program's window never becomes a string here. A value of an unexpected
//! type counts as absent. Only the entries of this process are returned.

use std::fmt;

use serde::de::{Deserialize, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};

use crate::names::name_ok;
use crate::{Facts, MAX_DEPTH, MAX_REPLY_BYTES, PlaceError, Shown, Version, Workspace};

/// The longest text value that is kept.
pub const MAX_TEXT_BYTES: usize = 256;

/// The most entries a window list may hold.
pub const MAX_ENTRIES: usize = 4096;

/// The most windows of this process that are kept.
pub const MAX_OURS: usize = 64;

/// The largest width or height in pixels that is kept.
pub const MAX_PIXELS: u32 = 65_535;

/// One window of this process as the desktop describes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Client {
    /// The window's address.
    pub address: u64,
    /// Where it is.
    pub facts: Facts,
    /// Its title now, when it is at most [`MAX_TEXT_BYTES`] long. Text a
    /// program chose: only compared, never sent and never logged.
    pub title: Option<String>,
}

/// Whether `bytes` are within the size and the nesting a reply may have.
/// Brackets inside strings do not count.
#[must_use]
pub fn within_bounds(bytes: &[u8]) -> bool {
    if bytes.len() > MAX_REPLY_BYTES {
        return false;
    }
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for &b in bytes {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'[' | b'{' => {
                depth += 1;
                if depth > MAX_DEPTH {
                    return false;
                }
            }
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    true
}

/// A window address: hexadecimal, with or without `0x` in front, at most
/// sixteen digits and not zero.
#[must_use]
pub fn address(text: &str) -> Option<u64> {
    let digits = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text);
    if digits.is_empty() || digits.len() > 16 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u64::from_str_radix(digits, 16).ok().filter(|a| *a != 0)
}

/// A version at the start of `text`: two or three numbers separated by
/// dots, with or without a `v` in front. What follows is ignored.
#[must_use]
pub fn parse_version(text: &str) -> Option<Version> {
    let text = text.trim_start();
    let text = text.strip_prefix('v').unwrap_or(text);
    let mut numbers = [0u32; 3];
    let mut count = 0;
    let mut rest = text;
    while count < 3 {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 || digits > 6 {
            break;
        }
        numbers[count] = rest[..digits].parse().ok()?;
        count += 1;
        rest = &rest[digits..];
        match rest.strip_prefix('.') {
            Some(after) => rest = after,
            None => break,
        }
    }
    (count >= 2).then_some(Version {
        major: numbers[0],
        minor: numbers[1],
        patch: numbers[2],
    })
}

/// One line of Hyprland's event socket that matters here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event<'a> {
    /// A window opened.
    Opened {
        /// Its address.
        address: u64,
        /// Its class (the application id on Wayland).
        class: &'a str,
        /// Its title when it opened: whatever the program in it set.
        title: &'a str,
    },
    /// A window closed.
    Closed {
        /// Its address.
        address: u64,
    },
    /// A window moved to another workspace.
    Moved {
        /// Its address.
        address: u64,
        /// The workspace, when its name is one that is kept.
        workspace: Option<Workspace>,
    },
    /// A window changed between floating and tiled.
    Floating {
        /// Its address.
        address: u64,
        /// Whether it floats now.
        floating: bool,
    },
    /// The full screen or maximised state of some window changed; the
    /// event does not say which (`fullscreen>>0` or `1`).
    Fullscreen,
    /// Another window has the focus.
    Active {
        /// Its address.
        address: u64,
    },
}

/// Reads one event line, `EVENT>>DATA`. `None` for every event that does
/// not matter here and for a line that is not what is documented.
#[must_use]
pub fn event(line: &str) -> Option<Event<'_>> {
    let (name, data) = line.split_once(">>")?;
    match name {
        "openwindow" => {
            // Address, workspace name, class, title. The title comes last
            // and may hold commas of its own.
            let mut parts = data.splitn(4, ',');
            let address = address(parts.next()?)?;
            let _workspace = parts.next()?;
            let class = parts.next()?;
            let title = parts.next().unwrap_or("");
            Some(Event::Opened {
                address,
                class,
                title,
            })
        }
        "closewindow" => Some(Event::Closed {
            address: address(data)?,
        }),
        "movewindowv2" => {
            let mut parts = data.splitn(3, ',');
            let address = address(parts.next()?)?;
            let id = parts.next()?;
            let name = parts.next()?;
            let workspace = name_ok(name).then(|| Workspace {
                name: name.to_owned(),
                number: id.parse::<i32>().ok().filter(|n| *n >= 1),
            });
            Some(Event::Moved { address, workspace })
        }
        "changefloatingmode" => {
            let (window, mode) = data.split_once(',')?;
            let floating = match mode {
                "0" => false,
                "1" => true,
                _ => return None,
            };
            Some(Event::Floating {
                address: address(window)?,
                floating,
            })
        }
        "fullscreen" => matches!(data, "0" | "1").then_some(Event::Fullscreen),
        "activewindowv2" => Some(Event::Active {
            address: address(data)?,
        }),
        _ => None,
    }
}

/// A name of a value that is looked at.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Key {
    Address,
    Pid,
    Workspace,
    Floating,
    At,
    Size,
    Id,
    Name,
    Version,
    Tag,
    Title,
    Fullscreen,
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
                    "address" => Key::Address,
                    "pid" => Key::Pid,
                    "workspace" => Key::Workspace,
                    "floating" => Key::Floating,
                    "at" => Key::At,
                    "size" => Key::Size,
                    "id" => Key::Id,
                    "name" => Key::Name,
                    "version" => Key::Version,
                    "tag" => Key::Tag,
                    "title" => Key::Title,
                    "fullscreen" => Key::Fullscreen,
                    _ => Key::Other,
                })
            }
        }
        d.deserialize_str(V)
    }
}

/// A value that is looked at, reduced to what can be used. Anything else
/// is `Other`, and what it held was skipped.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum Small {
    #[default]
    Other,
    Bool(bool),
    Int(i64),
    Text(String),
    /// A list of two whole numbers.
    Pair(i64, i64),
    /// An object: its `id` and its `name`.
    Named {
        id: Option<i64>,
        name: Option<String>,
    },
}

impl Small {
    fn text(self) -> Option<String> {
        match self {
            Self::Text(s) => Some(s),
            _ => None,
        }
    }

    fn int(&self) -> Option<i64> {
        match self {
            Self::Int(n) => Some(*n),
            _ => None,
        }
    }
}

fn whole(v: f64) -> Small {
    if v.is_finite() && v.fract() == 0.0 && v.abs() < 9.0e15 {
        Small::Int(v as i64)
    } else {
        Small::Other
    }
}

struct SmallVisitor {
    /// Lists and objects are looked into (one level only).
    nested: bool,
}

impl<'de> Visitor<'de> for SmallVisitor {
    type Value = Small;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any value")
    }

    fn visit_bool<E>(self, v: bool) -> Result<Small, E> {
        Ok(Small::Bool(v))
    }

    fn visit_i64<E>(self, v: i64) -> Result<Small, E> {
        Ok(Small::Int(v))
    }

    fn visit_u64<E>(self, v: u64) -> Result<Small, E> {
        Ok(i64::try_from(v).map_or(Small::Other, Small::Int))
    }

    fn visit_f64<E>(self, v: f64) -> Result<Small, E> {
        Ok(whole(v))
    }

    fn visit_str<E>(self, v: &str) -> Result<Small, E> {
        Ok(if v.len() <= MAX_TEXT_BYTES {
            Small::Text(v.to_owned())
        } else {
            Small::Other
        })
    }

    fn visit_unit<E>(self) -> Result<Small, E> {
        Ok(Small::Other)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Small, A::Error> {
        if !self.nested {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            return Ok(Small::Other);
        }
        let mut items = [0i64; 2];
        let mut count = 0usize;
        let mut plain = true;
        while let Some(item) = seq.next_element::<Scalar>()? {
            match item.0.int() {
                Some(n) if count < 2 => items[count] = n,
                _ => plain = false,
            }
            count = count.saturating_add(1);
        }
        Ok(if plain && count == 2 {
            Small::Pair(items[0], items[1])
        } else {
            Small::Other
        })
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Small, A::Error> {
        if !self.nested {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            return Ok(Small::Other);
        }
        let (mut id, mut name) = (None, None);
        while let Some(key) = map.next_key::<Key>()? {
            match key {
                Key::Id => id = map.next_value::<Scalar>()?.0.int(),
                Key::Name => name = map.next_value::<Scalar>()?.0.text(),
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Small::Named { id, name })
    }
}

impl<'de> Deserialize<'de> for Small {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(SmallVisitor { nested: true })
    }
}

/// A [`Small`] that is not looked into.
struct Scalar(Small);

impl<'de> Deserialize<'de> for Scalar {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(SmallVisitor { nested: false }).map(Self)
    }
}

/// The values of one object that are looked at.
#[derive(Default)]
struct Entry {
    address: Small,
    pid: Small,
    workspace: Small,
    floating: Small,
    at: Small,
    size: Small,
    version: Small,
    tag: Small,
    title: Small,
    fullscreen: Small,
}

impl<'de> Deserialize<'de> for Entry {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Entry;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Entry, A::Error> {
                let mut e = Entry::default();
                while let Some(key) = map.next_key::<Key>()? {
                    let slot = match key {
                        Key::Address => &mut e.address,
                        Key::Pid => &mut e.pid,
                        Key::Workspace => &mut e.workspace,
                        Key::Floating => &mut e.floating,
                        Key::At => &mut e.at,
                        Key::Size => &mut e.size,
                        Key::Version => &mut e.version,
                        Key::Tag => &mut e.tag,
                        Key::Title => &mut e.title,
                        Key::Fullscreen => &mut e.fullscreen,
                        Key::Id | Key::Name | Key::Other => {
                            map.next_value::<IgnoredAny>()?;
                            continue;
                        }
                    };
                    *slot = map.next_value::<Small>()?;
                }
                Ok(e)
            }
        }
        d.deserialize_map(V)
    }
}

impl Entry {
    /// The window this entry describes, when it has an address and its
    /// process is `pid`.
    fn client(self, pid: u32) -> Option<Client> {
        if self.pid.int() != Some(i64::from(pid)) {
            return None;
        }
        let address = address(&self.address.text()?)?;
        let workspace = workspace(self.workspace);
        let floating = match self.floating {
            Small::Bool(b) => Some(b),
            _ => None,
        };
        let position = match self.at {
            Small::Pair(x, y) => i32::try_from(x).ok().zip(i32::try_from(y).ok()),
            _ => None,
        };
        let pixels = |n: i64| {
            u32::try_from(n)
                .ok()
                .filter(|n| (1..=MAX_PIXELS).contains(n))
        };
        let size = match self.size {
            Small::Pair(w, h) => pixels(w).zip(pixels(h)),
            _ => None,
        };
        // Where a tiled window sits is the desktop's business; only a
        // floating window's place is kept.
        let floats = floating == Some(true);
        Some(Client {
            title: self.title.text(),
            address,
            facts: Facts {
                workspace,
                floating,
                position: position.filter(|_| floats),
                size: size.filter(|_| floats),
                state: shown(&self.fullscreen),
            },
        })
    }
}

/// A window's `workspace` value: an object with a name that may be kept,
/// and its number when that is 1 or more. Anything else is not known.
fn workspace(value: Small) -> Option<Workspace> {
    match value {
        Small::Named {
            id,
            name: Some(name),
        } if name_ok(&name) => Some(Workspace {
            name,
            number: id.and_then(|n| i32::try_from(n).ok()).filter(|n| *n >= 1),
        }),
        _ => None,
    }
}

/// A window's `fullscreen` in the window list: 0 neither, 1 maximised, 2
/// full screen (Hyprland 0.57, measured). Anything else is not known.
fn shown(value: &Small) -> Option<Shown> {
    match value.int()? {
        0 => Some(Shown::Normal),
        1 => Some(Shown::Maximized),
        2 => Some(Shown::Fullscreen),
        _ => None,
    }
}

struct Ours {
    pid: u32,
}

impl<'de> Visitor<'de> for Ours {
    type Value = Vec<Client>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a list of windows")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<Client>, A::Error> {
        let mut out: Vec<Client> = Vec::new();
        let mut seen = 0usize;
        while let Some(entry) = seq.next_element::<Entry>()? {
            seen += 1;
            if seen > MAX_ENTRIES {
                return Err(serde::de::Error::custom("too many windows"));
            }
            if out.len() < MAX_OURS
                && let Some(client) = entry.client(self.pid)
                && out.iter().all(|c| c.address != client.address)
            {
                out.push(client);
            }
        }
        Ok(out)
    }
}

/// The windows of process `pid` in a window list (Hyprland: the reply to
/// `clients` with JSON output). Everything else is dropped here.
///
/// # Errors
///
/// [`PlaceError::TooLarge`] for a reply over the size limit,
/// [`PlaceError::Malformed`] for one that is nested too deep, is not a
/// list of objects or holds too many entries.
pub fn clients(bytes: &[u8], pid: u32) -> Result<Vec<Client>, PlaceError> {
    check(bytes)?;
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let out = de
        .deserialize_seq(Ours { pid })
        .map_err(|_| PlaceError::Malformed)?;
    de.end().map_err(|_| PlaceError::Malformed)?;
    Ok(out)
}

/// The window that has the keyboard focus, as the desktop describes it.
/// It may be another program's window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Active {
    /// Its address.
    pub address: u64,
    /// Its workspace, when that is known and its name may be kept.
    pub workspace: Option<Workspace>,
}

/// The two values of the active window that are looked at. Every other
/// value, the title among them, is skipped without being stored: the
/// window may be another program's.
#[derive(Default)]
struct ActiveEntry {
    address: Small,
    workspace: Small,
}

impl<'de> Deserialize<'de> for ActiveEntry {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = ActiveEntry;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<ActiveEntry, A::Error> {
                let mut e = ActiveEntry::default();
                while let Some(key) = map.next_key::<Key>()? {
                    match key {
                        Key::Address => e.address = map.next_value::<Small>()?,
                        Key::Workspace => e.workspace = map.next_value::<Small>()?,
                        _ => {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(e)
            }
        }
        d.deserialize_map(V)
    }
}

/// The active window in an active window report (Hyprland: the reply to
/// `activewindow` with JSON output). `None` when the report names no
/// window: an object without an address that can be read.
///
/// # Errors
///
/// As [`clients`]; also [`PlaceError::Malformed`] when the reply is not
/// one object.
pub fn active(bytes: &[u8]) -> Result<Option<Active>, PlaceError> {
    check(bytes)?;
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let entry = ActiveEntry::deserialize(&mut de).map_err(|_| PlaceError::Malformed)?;
    de.end().map_err(|_| PlaceError::Malformed)?;
    let Some(address) = entry.address.text().and_then(|a| address(&a)) else {
        return Ok(None);
    };
    Ok(Some(Active {
        address,
        workspace: workspace(entry.workspace),
    }))
}

/// The version in a version report (Hyprland: the reply to `version` with
/// JSON output): the value named `version`, else the one named `tag`.
///
/// # Errors
///
/// As [`clients`]; also [`PlaceError::Malformed`] when neither value
/// holds a version.
pub fn version(bytes: &[u8]) -> Result<Version, PlaceError> {
    check(bytes)?;
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let entry = Entry::deserialize(&mut de).map_err(|_| PlaceError::Malformed)?;
    de.end().map_err(|_| PlaceError::Malformed)?;
    [entry.version, entry.tag]
        .into_iter()
        .filter_map(Small::text)
        .find_map(|t| parse_version(&t))
        .ok_or(PlaceError::Malformed)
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

#[cfg(test)]
mod tests {
    use super::*;

    const PID: u32 = 4242;

    fn ws(name: &str, number: Option<i32>) -> Option<Workspace> {
        Some(Workspace {
            name: name.to_owned(),
            number,
        })
    }

    #[test]
    fn only_our_windows_are_kept() {
        let reply = br#"[
          {"address": "0x55d4c0a1b2c0", "mapped": true, "hidden": false,
           "at": [20, 60], "size": [1200, 800],
           "workspace": {"id": 3, "name": "3"}, "floating": false,
           "monitor": 0, "class": "test.app.Terminal", "title": "one",
           "pid": 4242, "xwayland": false, "pinned": false},
          {"address": "0x55d4c0ffee00", "at": [0, 0], "size": [800, 600],
           "workspace": {"id": 1, "name": "1"}, "floating": true,
           "class": "another.program", "title": "a secret title", "pid": 999},
          {"address": "0x55d4c0a1c000", "at": [100, 120], "size": [640, 480],
           "workspace": {"id": -98, "name": "special:pad"}, "floating": true,
           "class": "test.app.Terminal", "title": "two", "pid": 4242}
        ]"#;
        let got = clients(reply, PID).unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].address, 0x55d4_c0a1_b2c0);
        assert_eq!(got[0].facts.workspace, ws("3", Some(3)));
        assert_eq!(got[0].facts.floating, Some(false));
        // A tiled window's position and size are not kept.
        assert_eq!(got[0].facts.position, None);
        assert_eq!(got[0].facts.size, None);
        assert_eq!(got[1].address, 0x55d4_c0a1_c000);
        assert_eq!(got[1].facts.workspace, ws("special:pad", None));
        assert_eq!(got[1].facts.position, Some((100, 120)));
        assert_eq!(got[1].facts.size, Some((640, 480)));
        assert!(clients(reply, 1).unwrap().is_empty());
    }

    #[test]
    fn the_state_is_read_from_fullscreen() {
        let reply = br#"[
          {"address": "0x10", "pid": 4242, "fullscreen": 0, "fullscreenClient": 0},
          {"address": "0x20", "pid": 4242, "fullscreen": 1, "fullscreenClient": 1},
          {"address": "0x30", "pid": 4242, "fullscreen": 2, "fullscreenClient": 2},
          {"address": "0x40", "pid": 4242, "fullscreen": 3},
          {"address": "0x50", "pid": 4242, "fullscreen": "1"},
          {"address": "0x60", "pid": 4242}
        ]"#;
        let got = clients(reply, PID).unwrap();
        let state = |a: u64| {
            got.iter()
                .find(|c| c.address == a)
                .and_then(|c| c.facts.state)
        };
        assert_eq!(state(0x10), Some(Shown::Normal));
        assert_eq!(state(0x20), Some(Shown::Maximized));
        assert_eq!(state(0x30), Some(Shown::Fullscreen));
        assert_eq!(state(0x40), None);
        assert_eq!(state(0x50), None);
        assert_eq!(state(0x60), None);
    }

    #[test]
    fn a_value_of_the_wrong_type_counts_as_absent() {
        let reply = br#"[
          {"address": "55d4c0a1b2c0", "pid": 4242, "workspace": "3",
           "floating": 1, "at": "20,60", "size": [1200]},
          {"address": 12, "pid": 4242},
          {"address": "0xzz", "pid": 4242},
          {"address": "0x10", "pid": "4242"},
          {"address": "0x20", "pid": 4242.0, "floating": true,
           "at": [1.0, -2.0], "size": [0, 10], "workspace": {"id": "x", "name": 7}},
          {"address": "0x30", "pid": 4242, "floating": true,
           "at": [1, 2, 3], "size": [[1], 2],
           "workspace": {"id": 0, "name": "has space"}},
          {"address": "0x40", "pid": 4242, "floating": true,
           "at": [99999999999, 2], "size": [70000, 2],
           "workspace": {"name": "mail", "id": 5000000000}}
        ]"#;
        let got = clients(reply, PID).unwrap();
        let by = |a: u64| got.iter().find(|c| c.address == a).map(|c| c.facts.clone());
        assert_eq!(by(0x55d4_c0a1_b2c0), Some(Facts::default()));
        assert_eq!(by(0x10), None);
        assert_eq!(
            by(0x20),
            Some(Facts {
                workspace: None,
                floating: Some(true),
                position: Some((1, -2)),
                size: None,
                state: None,
            })
        );
        let odd = by(0x30).unwrap();
        assert_eq!((odd.workspace, odd.position, odd.size), (None, None, None));
        let big = by(0x40).unwrap();
        assert_eq!(big.workspace, ws("mail", None));
        assert_eq!((big.position, big.size), (None, None));
        assert_eq!(got.len(), 4);
    }

    #[test]
    fn a_reply_that_is_not_a_list_of_objects_is_refused() {
        for bad in [
            &b""[..],
            b"ok",
            b"{}",
            b"[1, 2]",
            b"[[]]",
            b"[{\"pid\": 4242}",
            b"[{\"pid\": 4242}] trailing",
            b"\"text\"",
            b"null",
            b"[{\"pid\": 4242,}]",
        ] {
            assert_eq!(
                clients(bad, PID),
                Err(PlaceError::Malformed),
                "{:?}",
                String::from_utf8_lossy(bad)
            );
        }
        assert_eq!(clients(b"[]", PID), Ok(Vec::new()));
        assert_eq!(clients(b" [ { } ] ", PID), Ok(Vec::new()));
    }

    #[test]
    fn nesting_and_size_are_bounded() {
        let deep = |n: usize| {
            let mut s = String::from("[{\"pid\": 4242, \"address\": \"0x1\", \"x\": ");
            s.push_str(&"[".repeat(n));
            s.push_str(&"]".repeat(n));
            s.push_str("}]");
            s
        };
        assert_eq!(clients(deep(30).as_bytes(), PID).unwrap().len(), 1);
        assert_eq!(
            clients(deep(31).as_bytes(), PID),
            Err(PlaceError::Malformed)
        );
        assert_eq!(
            clients(deep(100_000).as_bytes(), PID),
            Err(PlaceError::Malformed)
        );
        // A bracket inside a string is text.
        let quoted = format!(
            "[{{\"pid\": 4242, \"address\": \"0x1\", \"title\": \"{}\\\"{}\"}}]",
            "[".repeat(100),
            "{".repeat(100)
        );
        assert_eq!(clients(quoted.as_bytes(), PID).unwrap().len(), 1);

        let mut large = vec![b' '; MAX_REPLY_BYTES - 1];
        large[0] = b'[';
        large.push(b']');
        assert_eq!(large.len(), MAX_REPLY_BYTES);
        assert_eq!(clients(&large, PID), Ok(Vec::new()));
        large.insert(1, b' ');
        assert_eq!(clients(&large, PID), Err(PlaceError::TooLarge));
        assert_eq!(version(&large), Err(PlaceError::TooLarge));
    }

    #[test]
    fn counts_and_lengths_are_bounded() {
        let entry =
            |i: usize, pid: u32| format!("{{\"address\": \"0x{:x}\", \"pid\": {pid}}}", i + 1);
        let list = |n: usize, pid: u32| {
            let items: Vec<String> = (0..n).map(|i| entry(i, pid)).collect();
            format!("[{}]", items.join(","))
        };
        assert_eq!(
            clients(list(MAX_OURS + 40, PID).as_bytes(), PID)
                .unwrap()
                .len(),
            MAX_OURS
        );
        assert_eq!(
            clients(list(MAX_ENTRIES, 7).as_bytes(), PID),
            Ok(Vec::new())
        );
        assert_eq!(
            clients(list(MAX_ENTRIES + 1, 7).as_bytes(), PID),
            Err(PlaceError::Malformed)
        );
        // The same address twice is one window.
        let twice = format!("[{0},{0}]", entry(4, PID));
        assert_eq!(clients(twice.as_bytes(), PID).unwrap().len(), 1);
        // A name longer than the limit is not kept.
        let long = format!(
            "[{{\"address\": \"0x1\", \"pid\": 4242, \"workspace\": {{\"id\": 2, \"name\": \"{}\"}}}}]",
            "a".repeat(MAX_TEXT_BYTES + 1)
        );
        assert_eq!(
            clients(long.as_bytes(), PID).unwrap()[0].facts.workspace,
            None
        );
    }

    #[test]
    fn the_active_window_is_read_by_its_address_and_workspace() {
        // Another program's window: no process filter, the title not kept.
        let reply = br#"{"address": "0x55d4c0ffee00", "mapped": true, "hidden": false,
            "at": [0, 0], "size": [800, 600], "workspace": {"id": 3, "name": "3"},
            "floating": false, "monitor": 0, "class": "another.program",
            "title": "a secret title", "pid": 999, "fullscreen": 0,
            "grouped": [], "tags": [], "focusHistoryID": 0}"#;
        assert_eq!(
            active(reply),
            Ok(Some(Active {
                address: 0x55d4_c0ff_ee00,
                workspace: ws("3", Some(3)),
            }))
        );
        let named = br#"{"workspace": {"id": -98, "name": "special:pad"}, "address": "0x10"}"#;
        assert_eq!(
            active(named),
            Ok(Some(Active {
                address: 0x10,
                workspace: ws("special:pad", None),
            }))
        );
    }

    #[test]
    fn an_active_window_report_without_an_address_names_no_window() {
        for none in [
            &b"{}"[..],
            b" { } ",
            b"{\"address\": \"\"}",
            b"{\"address\": \"0x0\"}",
            b"{\"address\": 16, \"workspace\": {\"id\": 1, \"name\": \"1\"}}",
            b"{\"address\": \"0xzz\"}",
            b"{\"address\": null}",
            b"{\"title\": \"x\", \"workspace\": {\"id\": 1, \"name\": \"1\"}}",
        ] {
            assert_eq!(
                active(none),
                Ok(None),
                "{:?}",
                String::from_utf8_lossy(none)
            );
        }
    }

    #[test]
    fn an_active_window_without_a_workspace_that_can_be_kept_has_none() {
        for reply in [
            &br#"{"address": "0x10"}"#[..],
            br#"{"address": "0x10", "workspace": "1"}"#,
            br#"{"address": "0x10", "workspace": {"id": 1}}"#,
            br#"{"address": "0x10", "workspace": {"id": "1", "name": 1}}"#,
            br#"{"address": "0x10", "workspace": {"id": 1, "name": "has space"}}"#,
            br#"{"address": "0x10", "workspace": null}"#,
        ] {
            assert_eq!(
                active(reply),
                Ok(Some(Active {
                    address: 0x10,
                    workspace: None
                })),
                "{:?}",
                String::from_utf8_lossy(reply)
            );
        }
        // A number below 1 is no number; the name is kept.
        assert_eq!(
            active(br#"{"address": "0x10", "workspace": {"id": 0, "name": "mail"}}"#),
            Ok(Some(Active {
                address: 0x10,
                workspace: ws("mail", None)
            }))
        );
    }

    #[test]
    fn an_active_window_report_that_is_not_one_object_is_refused() {
        for bad in [
            &b""[..],
            b"ok",
            b"Invalid",
            b"[]",
            b"[{\"address\": \"0x10\"}]",
            b"\"0x10\"",
            b"null",
            b"{\"address\": \"0x10\"",
            b"{\"address\": \"0x10\"} {}",
            b"{\"address\": \"0x10\",}",
        ] {
            assert_eq!(
                active(bad),
                Err(PlaceError::Malformed),
                "{:?}",
                String::from_utf8_lossy(bad)
            );
        }
        let mut deep = String::from("{\"address\": \"0x10\", \"x\": ");
        deep.push_str(&"[".repeat(40));
        deep.push_str(&"]".repeat(40));
        deep.push('}');
        assert_eq!(active(deep.as_bytes()), Err(PlaceError::Malformed));
        let mut large = vec![b' '; MAX_REPLY_BYTES - 1];
        large[0] = b'{';
        large.push(b'}');
        assert_eq!(large.len(), MAX_REPLY_BYTES);
        assert_eq!(active(&large), Ok(None));
        large.insert(1, b' ');
        assert_eq!(active(&large), Err(PlaceError::TooLarge));
    }

    #[test]
    fn an_address_is_hexadecimal_with_or_without_its_prefix() {
        assert_eq!(address("0x55d4c0a1b2c0"), Some(0x55d4_c0a1_b2c0));
        assert_eq!(address("55d4c0a1b2c0"), Some(0x55d4_c0a1_b2c0));
        assert_eq!(address("0XFF"), Some(255));
        assert_eq!(address("ffffffffffffffff"), Some(u64::MAX));
        for bad in [
            "",
            "0x",
            "0",
            "0x0",
            "x12",
            "12 ",
            "-1",
            "+1",
            "1ffffffffffffffff",
            "12g",
        ] {
            assert_eq!(address(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_version_is_two_or_three_numbers() {
        let v = |major, minor, patch| {
            Some(Version {
                major,
                minor,
                patch,
            })
        };
        assert_eq!(parse_version("0.57.2"), v(0, 57, 2));
        assert_eq!(parse_version("v0.55.0"), v(0, 55, 0));
        assert_eq!(parse_version("0.54"), v(0, 54, 0));
        assert_eq!(parse_version("v0.57.2-12-gabcdef0"), v(0, 57, 2));
        assert_eq!(parse_version("1.2.3.4"), v(1, 2, 3));
        for bad in ["", "v", "57", "abc", ".5", "0.", "0.x", "9999999.1"] {
            assert_eq!(parse_version(bad), None, "{bad:?}");
        }
        assert!(parse_version("0.54.9").unwrap() < crate::HYPRLAND_MINIMUM);
        assert!(parse_version("0.55.4").unwrap() < crate::HYPRLAND_MINIMUM);
        assert!(parse_version("0.56").unwrap() >= crate::HYPRLAND_MINIMUM);
        assert!(parse_version("1.0").unwrap() >= crate::HYPRLAND_MINIMUM);
    }

    #[test]
    fn a_version_report_is_read_by_its_two_names() {
        let both = br#"{"branch": "main", "commit": "abc", "version": "0.57.2",
            "dirty": false, "tag": "v0.57.2", "flags": ["a", {"b": [1]}]}"#;
        assert_eq!(
            version(both),
            Ok(Version {
                major: 0,
                minor: 57,
                patch: 2
            })
        );
        let tag = br#"{"tag": "v0.54.1-3-gdeadbee", "version": 3}"#;
        assert_eq!(
            version(tag),
            Ok(Version {
                major: 0,
                minor: 54,
                patch: 1
            })
        );
        for bad in [
            &b"{}"[..],
            b"[]",
            b"0.57.2",
            b"{\"version\": \"new\"}",
            b"{\"tag\": null}",
        ] {
            assert_eq!(version(bad), Err(PlaceError::Malformed));
        }
    }

    #[test]
    fn event_lines_are_read_as_documented() {
        assert_eq!(
            event("openwindow>>55d4c0a1b2c0,3,test.app.Terminal,a title, with commas"),
            Some(Event::Opened {
                address: 0x55d4_c0a1_b2c0,
                class: "test.app.Terminal",
                title: "a title, with commas"
            })
        );
        assert_eq!(
            event("openwindow>>0x10,special:pad,other,"),
            Some(Event::Opened {
                address: 0x10,
                class: "other",
                title: ""
            })
        );
        assert_eq!(
            event("closewindow>>55d4c0a1b2c0"),
            Some(Event::Closed {
                address: 0x55d4_c0a1_b2c0
            })
        );
        assert_eq!(
            event("movewindowv2>>10,4,mail"),
            Some(Event::Moved {
                address: 0x10,
                workspace: ws("mail", Some(4))
            })
        );
        assert_eq!(
            event("movewindowv2>>10,-98,special:pad"),
            Some(Event::Moved {
                address: 0x10,
                workspace: ws("special:pad", None)
            })
        );
        assert_eq!(
            event("movewindowv2>>10,2,my mail, and more"),
            Some(Event::Moved {
                address: 0x10,
                workspace: None
            })
        );
        assert_eq!(
            event("changefloatingmode>>10,1"),
            Some(Event::Floating {
                address: 0x10,
                floating: true
            })
        );
        assert_eq!(
            event("changefloatingmode>>10,0"),
            Some(Event::Floating {
                address: 0x10,
                floating: false
            })
        );
        for other in [
            "",
            "openwindow",
            "openwindow>>",
            "openwindow>>zz,1,class,title",
            "openwindow>>10,1",
            "closewindow>>",
            "closewindow>>10,extra",
            "movewindowv2>>10,4",
            "movewindow>>10,4",
            "changefloatingmode>>10,2",
            "changefloatingmode>>10",
            "workspace>>3",
            "activewindow>>class,title",
            "monitoraddedv2>>1,DP-1,a monitor",
        ] {
            assert_eq!(event(other), None, "{other:?}");
        }
    }
}
