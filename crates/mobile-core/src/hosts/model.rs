//! The three state files of the hosts module (mobile spec 6.3): strict
//! JSON, `v: 1`, unknown or repeated members refused, at most 64 KiB, every
//! value checked on read and before a write. Formats:
//!
//! ```text
//! hosts.json     {"v":1,"hosts":[{"id":<32 hex>,"label":<str|null>,"route":"auto"|"direct_only"|"hosted_only",
//!                 "push":<bool>,"key_changed_ms":<u64|null>,"last_connected_ms":<u64|null>,
//!                 "last_session":<hex|null>,"last_pane":<u64|null>[,"revoked_ms":<u64>]
//!                 [,"role":"ro"|"rw"|"admin"]}, ...]}
//! settings.json  {"v":1,"relay_url":<URL without credential|null>,"relay_credential":<bool>,
//!                 "sync_url":<URL without credential|null>,"sync_credential":<bool>,"theme":<str>,
//!                 "font_size":<6..=32>,"cursor_block":<bool>,"key_row":[<"esc"|...|{"text":<str>}>],
//!                 "secure_screen":<bool>,"app_lock":<bool>,"app_lock_after_s":0|60|300|900,
//!                 "lockscreen_details":<bool>,"clipboard_clear":<bool>,"osc52":"ask"|"allow"|"never",
//!                 "push_enabled":<bool>,"device_label":<str|null>}
//! last-view.json {"v":1,"host":<32 hex>,"session":<hex>,"pane":<u64|null>,"scroll":<u64|null>}
//! ```
//!
//! No secret is in any of them: the credentials of the relay and sync URLs
//! live in the key store (`<APP_ID>.services`), and the files say only
//! whether one is stored.

use hermitty_grant::{Service, ServiceUrl};
use hermitty_session_proto::text::is_clean;
use serde::{Deserialize, Serialize};

use crate::api::{DeviceRole, KeyRowItem, LastView, Osc52Policy, RoutePref, Settings};

use super::files::FILE_CAP;

/// The format version of the three files.
pub const VERSION: u32 = 1;
/// The most hosts in `hosts.json` (the known-daemons cap).
pub const MAX_HOSTS: usize = hermitty_pairing::MAX_KNOWN_DAEMONS;
/// A local label, a theme name, the device label (5.3 item 5: 64 bytes).
pub const LABEL_MAX: usize = 64;
/// The most keys in the key row.
pub const KEY_ROW_MAX: usize = 32;
/// A text key's text.
pub const KEY_TEXT_MAX: usize = 16;
/// A session id in hex: the wire `SessionId` is a `u64` (11.1).
pub const SESSION_HEX_MAX: usize = 16;
/// The font size range (5.5: pinch from 6 to 32 pt).
pub const FONT_MIN: f32 = 6.0;
/// See [`FONT_MIN`].
pub const FONT_MAX: f32 = 32.0;
/// The app lock timeouts offered (5.8: immediately, 1, 5 or 15 minutes).
pub const LOCK_AFTER: [u32; 4] = [0, 60, 300, 900];

/// Why a file body or a value was refused.
pub type Refusal = &'static str;

fn is_hex(s: &str, len: Option<usize>, max: usize) -> bool {
    !s.is_empty()
        && s.len() <= max
        && len.is_none_or(|l| s.len() == l)
        && s.len().is_multiple_of(2)
        && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A host id: the daemon key id, 32 lowercase hex digits (11.1).
#[must_use]
pub fn is_host_id(s: &str) -> bool {
    is_hex(s, Some(32), 32)
}

/// A session id as it crosses the boundary (11.1): the wire `SessionId`
/// (a `u64`) in lowercase hex without leading zeros, as the term module
/// writes it (`{:x}`): 1 to 16 digits, odd lengths included (session 3 is
/// `"3"`). Not a byte string, so not the even-length rule of [`is_hex`].
#[must_use]
pub fn is_session_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= SESSION_HEX_MAX
        && (s == "0" || !s.starts_with('0'))
        && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A label, theme name or device label: non-empty, clean, ≤ 64 bytes.
#[must_use]
pub fn is_label(s: &str) -> bool {
    !s.trim().is_empty() && is_clean(s, LABEL_MAX)
}

fn parse<T: for<'de> Deserialize<'de>>(b: &[u8]) -> Result<T, Refusal> {
    if b.len() > FILE_CAP {
        return Err("larger than 64 KiB");
    }
    serde_json::from_slice(b).map_err(|_| "not its JSON")
}

fn render<T: Serialize>(v: &T) -> Result<Vec<u8>, Refusal> {
    let b = serde_json::to_vec_pretty(v).map_err(|_| "not serialisable")?;
    if b.len() > FILE_CAP {
        return Err("larger than 64 KiB");
    }
    Ok(b)
}

// ------------------------------------------------------------- hosts.json

/// A route preference as stored.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteJson {
    /// `RoutePref::Auto`.
    #[default]
    Auto,
    /// `RoutePref::DirectOnly`.
    DirectOnly,
    /// `RoutePref::HostedOnly`.
    HostedOnly,
}

impl From<RoutePref> for RouteJson {
    fn from(p: RoutePref) -> Self {
        match p {
            RoutePref::Auto => Self::Auto,
            RoutePref::DirectOnly => Self::DirectOnly,
            RoutePref::HostedOnly => Self::HostedOnly,
        }
    }
}

impl From<RouteJson> for RoutePref {
    fn from(p: RouteJson) -> Self {
        match p {
            RouteJson::Auto => Self::Auto,
            RouteJson::DirectOnly => Self::DirectOnly,
            RouteJson::HostedOnly => Self::HostedOnly,
        }
    }
}

/// A role as stored: the one a host last gave this device (7.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RoleJson {
    /// `DeviceRole::ReadOnly`.
    #[serde(rename = "ro")]
    ReadOnly,
    /// `DeviceRole::ReadWrite`.
    #[serde(rename = "rw")]
    ReadWrite,
    /// `DeviceRole::Admin`.
    #[serde(rename = "admin")]
    Admin,
}

impl From<DeviceRole> for RoleJson {
    fn from(r: DeviceRole) -> Self {
        match r {
            DeviceRole::ReadOnly => Self::ReadOnly,
            DeviceRole::ReadWrite => Self::ReadWrite,
            DeviceRole::Admin => Self::Admin,
        }
    }
}

impl From<RoleJson> for DeviceRole {
    fn from(r: RoleJson) -> Self {
        match r {
            RoleJson::ReadOnly => Self::ReadOnly,
            RoleJson::ReadWrite => Self::ReadWrite,
            RoleJson::Admin => Self::Admin,
        }
    }
}

/// One host's local data.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostEntry {
    /// The daemon key id (hex).
    pub id: String,
    /// The user's label.
    pub label: Option<String>,
    /// The route preference.
    pub route: RouteJson,
    /// Notifications wanted for this host.
    pub push: bool,
    /// When a pinned-key mismatch was seen (6.5).
    pub key_changed_ms: Option<u64>,
    /// The last successful connection.
    pub last_connected_ms: Option<u64>,
    /// The last session viewed on this host.
    pub last_session: Option<String>,
    /// The last pane viewed.
    pub last_pane: Option<u64>,
    /// When the host refused this device as not paired (revoked there);
    /// cleared by pairing again. Absent when not set, so a file without a
    /// revoked host is what earlier versions wrote and read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_ms: Option<u64>,
    /// The role the host's hello last gave this device (it may have
    /// lowered or raised it since the pairing; 7.3). The role shown is the
    /// lower of this and the pairing's. Absent until a connection said
    /// one, so earlier files read unchanged; cleared by pairing again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<RoleJson>,
}

impl HostEntry {
    /// A newly paired host.
    #[must_use]
    pub fn new(id: String, push: bool) -> Self {
        Self {
            id,
            label: None,
            route: RouteJson::Auto,
            push,
            key_changed_ms: None,
            last_connected_ms: None,
            last_session: None,
            last_pane: None,
            revoked_ms: None,
            role: None,
        }
    }

    fn check(&self) -> Result<(), Refusal> {
        if !is_host_id(&self.id) {
            return Err("a host id");
        }
        if self.label.as_deref().is_some_and(|l| !is_label(l)) {
            return Err("a label");
        }
        if self
            .last_session
            .as_deref()
            .is_some_and(|s| !is_session_id(s))
        {
            return Err("a session id");
        }
        Ok(())
    }
}

/// `hosts.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostsFile {
    /// The hosts, at most one entry per id.
    pub hosts: Vec<HostEntry>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HostsJson {
    v: u32,
    hosts: Vec<HostEntry>,
}

impl HostsFile {
    /// Parses and checks a body.
    pub fn from_json(b: &[u8]) -> Result<Self, Refusal> {
        let j: HostsJson = parse(b)?;
        if j.v != VERSION {
            return Err("an unknown version");
        }
        let f = Self { hosts: j.hosts };
        f.check()?;
        Ok(f)
    }

    /// The body; refuses what [`HostsFile::from_json`] would refuse.
    pub fn to_json(&self) -> Result<Vec<u8>, Refusal> {
        self.check()?;
        render(&HostsJson {
            v: VERSION,
            hosts: self.hosts.clone(),
        })
    }

    fn check(&self) -> Result<(), Refusal> {
        if self.hosts.len() > MAX_HOSTS {
            return Err("too many hosts");
        }
        for (i, h) in self.hosts.iter().enumerate() {
            h.check()?;
            if self.hosts[..i].iter().any(|o| o.id == h.id) {
                return Err("a host twice");
            }
        }
        Ok(())
    }

    /// The entry of `id`.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&HostEntry> {
        self.hosts.iter().find(|h| h.id == id)
    }

    /// The entry of `id`, created with `push` when absent.
    pub fn entry(&mut self, id: &str, push: bool) -> &mut HostEntry {
        if let Some(i) = self.hosts.iter().position(|h| h.id == id) {
            return &mut self.hosts[i];
        }
        self.hosts.push(HostEntry::new(id.to_owned(), push));
        let last = self.hosts.len() - 1;
        &mut self.hosts[last]
    }

    /// Moves the entry of `old` to `new` (a promoted rotation, 7.3), its
    /// fields kept; an entry already under `new` stays and `old`'s goes.
    pub fn rekey(&mut self, old: &str, new: &str) {
        if self.get(new).is_some() {
            self.remove(old);
        } else if let Some(e) = self.hosts.iter_mut().find(|h| h.id == old) {
            e.id = new.to_owned();
        }
    }

    /// Removes the entry of `id`.
    pub fn remove(&mut self, id: &str) -> bool {
        let before = self.hosts.len();
        self.hosts.retain(|h| h.id != id);
        before != self.hosts.len()
    }
}

// ---------------------------------------------------------- settings.json

/// A key-row item as stored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum KeyJson {
    /// Escape.
    Esc,
    /// Tab.
    Tab,
    /// Control.
    Ctrl,
    /// Alt.
    Alt,
    /// Up.
    Up,
    /// Down.
    Down,
    /// Left.
    Left,
    /// Right.
    Right,
    /// Home.
    Home,
    /// End.
    End,
    /// Page up.
    PageUp,
    /// Page down.
    PageDown,
    /// The function-key page.
    FunctionPage,
    /// Paste.
    Paste,
    /// Hide the keyboard.
    HideKeyboard,
    /// A text key.
    Text(String),
}

impl From<&KeyRowItem> for KeyJson {
    fn from(k: &KeyRowItem) -> Self {
        match k {
            KeyRowItem::Esc => Self::Esc,
            KeyRowItem::Tab => Self::Tab,
            KeyRowItem::Ctrl => Self::Ctrl,
            KeyRowItem::Alt => Self::Alt,
            KeyRowItem::Up => Self::Up,
            KeyRowItem::Down => Self::Down,
            KeyRowItem::Left => Self::Left,
            KeyRowItem::Right => Self::Right,
            KeyRowItem::Home => Self::Home,
            KeyRowItem::End => Self::End,
            KeyRowItem::PageUp => Self::PageUp,
            KeyRowItem::PageDown => Self::PageDown,
            KeyRowItem::FunctionPage => Self::FunctionPage,
            KeyRowItem::Paste => Self::Paste,
            KeyRowItem::HideKeyboard => Self::HideKeyboard,
            KeyRowItem::Text { text } => Self::Text(text.clone()),
        }
    }
}

impl From<&KeyJson> for KeyRowItem {
    fn from(k: &KeyJson) -> Self {
        match k {
            KeyJson::Esc => Self::Esc,
            KeyJson::Tab => Self::Tab,
            KeyJson::Ctrl => Self::Ctrl,
            KeyJson::Alt => Self::Alt,
            KeyJson::Up => Self::Up,
            KeyJson::Down => Self::Down,
            KeyJson::Left => Self::Left,
            KeyJson::Right => Self::Right,
            KeyJson::Home => Self::Home,
            KeyJson::End => Self::End,
            KeyJson::PageUp => Self::PageUp,
            KeyJson::PageDown => Self::PageDown,
            KeyJson::FunctionPage => Self::FunctionPage,
            KeyJson::Paste => Self::Paste,
            KeyJson::HideKeyboard => Self::HideKeyboard,
            KeyJson::Text(text) => Self::Text { text: text.clone() },
        }
    }
}

/// The OSC 52 policy as stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Osc52Json {
    /// Ask.
    Ask,
    /// Allow.
    Allow,
    /// Never.
    Never,
}

/// `settings.json`: the settings of 5.8 without any credential.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsFile {
    /// Format version (1).
    pub v: u32,
    /// The relay URL without its credential.
    pub relay_url: Option<String>,
    /// Whether a relay credential is in the key store.
    pub relay_credential: bool,
    /// The sync URL without its credential.
    pub sync_url: Option<String>,
    /// Whether a sync credential is in the key store.
    pub sync_credential: bool,
    /// Terminal theme.
    pub theme: String,
    /// Font size (points).
    pub font_size: f32,
    /// Block cursor.
    pub cursor_block: bool,
    /// The key row.
    pub key_row: Vec<KeyJson>,
    /// Hide content in the app switcher and screenshots.
    pub secure_screen: bool,
    /// App lock.
    pub app_lock: bool,
    /// App lock timeout (s).
    pub app_lock_after_s: u32,
    /// Notification details on the lock screen.
    pub lockscreen_details: bool,
    /// Clear copied text after 2 minutes.
    pub clipboard_clear: bool,
    /// Programs' clipboard writes.
    pub osc52: Osc52Json,
    /// Notifications on.
    pub push_enabled: bool,
    /// The user's device label (`None`: the platform's device name).
    pub device_label: Option<String>,
    /// "Read new output" (14.4): screen readers announce new output.
    /// Absent in files written before it existed (off).
    #[serde(default)]
    pub read_new_output: bool,
}

/// The default key row (5.5).
#[must_use]
pub fn default_key_row() -> Vec<KeyJson> {
    let t = |s: &str| KeyJson::Text(s.to_owned());
    vec![
        KeyJson::Esc,
        KeyJson::Tab,
        KeyJson::Ctrl,
        KeyJson::Alt,
        KeyJson::Up,
        KeyJson::Down,
        KeyJson::Left,
        KeyJson::Right,
        t("|"),
        t("~"),
        t("/"),
        t("-"),
        KeyJson::Home,
        KeyJson::End,
        KeyJson::PageUp,
        KeyJson::PageDown,
        KeyJson::FunctionPage,
        KeyJson::Paste,
        KeyJson::HideKeyboard,
    ]
}

impl Default for SettingsFile {
    /// The defaults of 5.5 and 5.8.
    fn default() -> Self {
        Self {
            v: VERSION,
            relay_url: None,
            relay_credential: false,
            sync_url: None,
            sync_credential: false,
            theme: hermitty_theme::DEFAULT_THEME.to_owned(),
            font_size: 12.0,
            cursor_block: true,
            key_row: default_key_row(),
            secure_screen: true,
            app_lock: false,
            app_lock_after_s: 0,
            lockscreen_details: false,
            clipboard_clear: true,
            osc52: Osc52Json::Ask,
            push_enabled: false,
            device_label: None,
            read_new_output: false,
        }
    }
}

fn check_url(u: Option<&str>, kind: Service) -> Result<(), Refusal> {
    let Some(u) = u else { return Ok(()) };
    let p = ServiceUrl::parse(u, kind).map_err(|_| "a service URL")?;
    if p.credential().is_some() || p.base() != u {
        return Err("a service URL (not in its stored form)");
    }
    Ok(())
}

impl SettingsFile {
    /// Parses and checks a body.
    pub fn from_json(b: &[u8]) -> Result<Self, Refusal> {
        let s: Self = parse(b)?;
        s.check()?;
        Ok(s)
    }

    /// The body; refuses what [`SettingsFile::from_json`] would refuse.
    pub fn to_json(&self) -> Result<Vec<u8>, Refusal> {
        self.check()?;
        render(self)
    }

    /// The checks of a body and of `update_settings`.
    pub fn check(&self) -> Result<(), Refusal> {
        if self.v != VERSION {
            return Err("an unknown version");
        }
        check_url(self.relay_url.as_deref(), Service::Relay)?;
        check_url(self.sync_url.as_deref(), Service::Sync)?;
        if self.relay_url.is_none() && self.relay_credential
            || self.sync_url.is_none() && self.sync_credential
        {
            return Err("a credential without its URL");
        }
        if !is_label(&self.theme) {
            return Err("a theme name");
        }
        if !self.font_size.is_finite() || !(FONT_MIN..=FONT_MAX).contains(&self.font_size) {
            return Err("a font size (6 to 32 points)");
        }
        if self.key_row.len() > KEY_ROW_MAX {
            return Err("a key row (more than 32 keys)");
        }
        if self
            .key_row
            .iter()
            .any(|k| matches!(k, KeyJson::Text(t) if t.is_empty() || !is_clean(t, KEY_TEXT_MAX)))
        {
            return Err("a text key");
        }
        if !LOCK_AFTER.contains(&self.app_lock_after_s) {
            return Err("an app lock timeout (0, 60, 300 or 900 s)");
        }
        if self.device_label.as_deref().is_some_and(|l| !is_label(l)) {
            return Err("a device name");
        }
        Ok(())
    }

    /// The record of 11.2 (`device_name`: the label, else the platform's).
    #[must_use]
    pub fn to_record(&self, platform_name: &str) -> Settings {
        let redact = |u: &Option<String>, cred: bool, kind: Service| {
            let u = u.as_deref()?;
            let p = ServiceUrl::parse(u, kind).ok()?;
            Some(if cred {
                p.with_credential(Some("x"))
                    .map_or_else(|| p.redacted(), |c| c.redacted())
            } else {
                p.redacted()
            })
        };
        Settings {
            relay_url_redacted: redact(&self.relay_url, self.relay_credential, Service::Relay),
            sync_url_redacted: redact(&self.sync_url, self.sync_credential, Service::Sync),
            theme: self.theme.clone(),
            font_size: self.font_size,
            cursor_block: self.cursor_block,
            key_row: self.key_row.iter().map(KeyRowItem::from).collect(),
            secure_screen: self.secure_screen,
            app_lock: self.app_lock,
            app_lock_after_s: self.app_lock_after_s,
            lockscreen_details: self.lockscreen_details,
            clipboard_clear: self.clipboard_clear,
            osc52: match self.osc52 {
                Osc52Json::Ask => Osc52Policy::Ask,
                Osc52Json::Allow => Osc52Policy::Allow,
                Osc52Json::Never => Osc52Policy::Never,
            },
            push_enabled: self.push_enabled,
            device_name: self
                .device_label
                .clone()
                .unwrap_or_else(|| platform_name.to_owned()),
            read_new_output: self.read_new_output,
        }
    }

    /// This file with the user-editable fields of `s` (the `*_redacted`
    /// fields are ignored, 11.2); the device name equal to the platform's
    /// clears the label.
    #[must_use]
    pub fn with_record(&self, s: &Settings, platform_name: &str) -> Self {
        let name = s.device_name.trim();
        Self {
            theme: s.theme.clone(),
            font_size: s.font_size,
            cursor_block: s.cursor_block,
            key_row: s.key_row.iter().map(KeyJson::from).collect(),
            secure_screen: s.secure_screen,
            app_lock: s.app_lock,
            app_lock_after_s: s.app_lock_after_s,
            lockscreen_details: s.lockscreen_details,
            clipboard_clear: s.clipboard_clear,
            osc52: match s.osc52 {
                Osc52Policy::Ask => Osc52Json::Ask,
                Osc52Policy::Allow => Osc52Json::Allow,
                Osc52Policy::Never => Osc52Json::Never,
            },
            push_enabled: s.push_enabled,
            device_label: (name != platform_name.trim()).then(|| name.to_owned()),
            read_new_output: s.read_new_output,
            ..self.clone()
        }
    }
}

// --------------------------------------------------------- last-view.json

/// `last-view.json` (5.9).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LastViewFile {
    /// Format version (1).
    pub v: u32,
    /// The host id.
    pub host: String,
    /// The session id (hex).
    pub session: String,
    /// The pane.
    pub pane: Option<u64>,
    /// The scroll position (the top row's id), when scrolled back.
    pub scroll: Option<u64>,
}

impl LastViewFile {
    /// From the record of 11.2.
    #[must_use]
    pub fn of(v: &LastView, scroll: Option<u64>) -> Self {
        Self {
            v: VERSION,
            host: v.host.clone(),
            session: v.session.clone(),
            pane: v.pane,
            scroll,
        }
    }

    /// Parses and checks a body.
    pub fn from_json(b: &[u8]) -> Result<Self, Refusal> {
        let s: Self = parse(b)?;
        s.check()?;
        Ok(s)
    }

    /// The body.
    pub fn to_json(&self) -> Result<Vec<u8>, Refusal> {
        self.check()?;
        render(self)
    }

    fn check(&self) -> Result<(), Refusal> {
        if self.v != VERSION {
            return Err("an unknown version");
        }
        if !is_host_id(&self.host) {
            return Err("a host id");
        }
        if !is_session_id(&self.session) {
            return Err("a session id");
        }
        Ok(())
    }

    /// The record of 11.2.
    #[must_use]
    pub fn to_record(&self) -> LastView {
        LastView {
            host: self.host.clone(),
            session: self.session.clone(),
            pane: self.pane,
        }
    }
}
