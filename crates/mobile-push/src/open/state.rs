//! `<state>/mobile/push.json` (mobile spec 6.3; this crate owns the
//! format): the phone's push registrations per relay and the hosts index
//! that the opener tries keys from. The phone core writes it (keeping the
//! index in step with `daemons.json`); the iOS extension only reads it,
//! so it never parses `daemons.json` and this crate does not link
//! the pairing crate.
//!
//! Strict JSON, `v: 1`, at most 64 KiB, unknown fields refused, every
//! value checked ([`PushFile::check`]). No secret is in it: the token is
//! kept as its SHA-256 only, `K_notify` stays in the key store. A
//! `push_id` is a capability (whoever holds it can push to this phone),
//! so `Debug` does not show it.
//!
//! ```json
//! {"v":1,"seq":7,
//!  "current":{"provider":"fcm","token_sha256":"<64 hex>"},
//!  "relays":[{"url":"https://relay.example","push_id":"<32 hex>","provider":"fcm",
//!             "token_sha256":"<64 hex>","told":["<host key id>"],"vapid":null,"inbox_after":0}],
//!  "hosts":[{"id":"<32 hex>","name":"build box","epoch":2,"push":true,
//!            "relay":"https://relay.example","watch":"<32 hex>","failure":null}]}
//! ```

use std::path::Path;

use serde::{Deserialize, Serialize};

use super::files;

/// The file's name under `<state>/mobile/`.
pub const PUSH_FILE: &str = "push.json";
/// Its size cap (6.3).
pub const PUSH_FILE_MAX: usize = 64 << 10;
/// Most relays kept.
pub const MAX_RELAYS: usize = 16;
/// Most hosts in the index: the receiver's daemon bound (current and
/// previous epoch each: 128 keys, Phase 6 spec 10.3).
pub const MAX_HOSTS: usize = hermitty_relay_client::push::MAX_DAEMONS;
/// Longest relay URL (no credential), host name or failure code.
pub const MAX_URL: usize = 2048;
/// Longest host name kept.
pub const MAX_NAME: usize = 255;
/// Longest failure code.
pub const MAX_FAILURE: usize = 64;
/// Longest VAPID key (base64url of 65 bytes is 87 characters).
pub const MAX_VAPID: usize = 87;

/// Provider names as the relay spells them (Phase 6 spec 10.3, mobile
/// spec 18.5).
pub const PROVIDERS: [&str; 5] = ["apns", "fcm", "webpush", "unifiedpush", "fake"];

/// Why `push.json` could not be used.
#[derive(Debug)]
pub enum StateError {
    /// Reading or writing failed.
    Io(std::io::Error),
    /// The file is damaged (refused, never repaired: push is off until
    /// it is removed, 6.3).
    Damaged(&'static str),
}

impl std::fmt::Display for StateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "push state: {e}"),
            Self::Damaged(w) => write!(f, "push state is damaged ({w})"),
        }
    }
}

impl std::error::Error for StateError {}

/// The registration the phone holds now (the shell's latest token).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Current {
    /// The provider's wire name ([`PROVIDERS`]).
    pub provider: String,
    /// SHA-256 of the token as registered (64 lowercase hex).
    pub token_sha256: String,
}

/// One relay registration.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RelayEntry {
    /// The relay's origin (`scheme://host[:port]`, no credential).
    pub url: String,
    /// The registration's `push_id` (32 lowercase hex).
    pub push_id: String,
    /// The provider registered.
    pub provider: String,
    /// SHA-256 of the token registered (64 lowercase hex).
    pub token_sha256: String,
    /// Hosts sent `PushTarget` for this registration (key ids).
    pub told: Vec<String>,
    /// The relay's VAPID public key (`GET /v1/push/vapid`), when it has one.
    pub vapid: Option<String>,
    /// The inbox cursor of `missed_alerts` at this relay.
    pub inbox_after: u64,
}

impl std::fmt::Debug for RelayEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayEntry")
            .field("url", &self.url)
            .field("provider", &self.provider)
            .field("told", &self.told.len())
            .finish_non_exhaustive()
    }
}

/// One known host (a copy of the parts of `daemons.json` the opener
/// needs, plus the host's push setting).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostEntry {
    /// The daemon key id (32 lowercase hex).
    pub id: String,
    /// Its display name.
    pub name: String,
    /// Its current `K_notify` epoch.
    pub epoch: u32,
    /// Notifications wanted from this host.
    pub push: bool,
    /// The relay its watch named (origin), once known.
    pub relay: Option<String>,
    /// The watch handle it granted (32 lowercase hex), once known.
    pub watch: Option<String>,
    /// The last registration failure's code, if any.
    pub failure: Option<String>,
}

/// The whole file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PushFile {
    /// Format version: 1.
    pub v: u32,
    /// The device key's last signed-request seq (the relay refuses a seq
    /// that does not grow, so it survives restarts).
    pub seq: u64,
    /// The registration held now.
    pub current: Option<Current>,
    /// Registrations per relay.
    pub relays: Vec<RelayEntry>,
    /// The hosts index.
    pub hosts: Vec<HostEntry>,
}

impl Default for PushFile {
    fn default() -> Self {
        Self {
            v: 1,
            seq: 0,
            current: None,
            relays: Vec::new(),
            hosts: Vec::new(),
        }
    }
}

/// `s` is exactly `n` lowercase hex digits.
#[must_use]
pub fn is_hex(s: &str, n: usize) -> bool {
    s.len() == n && s.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

fn clean(s: &str, cap: usize) -> bool {
    s.len() <= cap
        && !s.chars().any(|c| {
            c.is_control()
                || matches!(c, '\u{200e}' | '\u{200f}' | '\u{061c}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

fn machine(s: &str, cap: usize) -> bool {
    !s.is_empty() && s.len() <= cap && s.bytes().all(|c| c.is_ascii_graphic())
}

fn origin_ok(s: &str) -> bool {
    machine(s, MAX_URL)
        && (s.starts_with("https://") || s.starts_with("http://"))
        && !s.contains('@')
}

impl PushFile {
    /// Checks every value; the first problem found.
    pub fn check(&self) -> Result<(), &'static str> {
        if self.v != 1 {
            return Err("unknown version");
        }
        if let Some(c) = &self.current
            && (!PROVIDERS.contains(&c.provider.as_str()) || !is_hex(&c.token_sha256, 64))
        {
            return Err("current registration");
        }
        if self.relays.len() > MAX_RELAYS {
            return Err("too many relays");
        }
        for (i, r) in self.relays.iter().enumerate() {
            if !origin_ok(&r.url)
                || !is_hex(&r.push_id, 32)
                || !PROVIDERS.contains(&r.provider.as_str())
                || !is_hex(&r.token_sha256, 64)
                || r.told.len() > MAX_HOSTS
                || r.told.iter().any(|h| !is_hex(h, 32))
                || r.vapid.as_ref().is_some_and(|v| !machine(v, MAX_VAPID))
            {
                return Err("relay entry");
            }
            if self.relays[..i].iter().any(|o| o.url == r.url) {
                return Err("relay twice");
            }
        }
        if self.hosts.len() > MAX_HOSTS {
            return Err("too many hosts");
        }
        for (i, h) in self.hosts.iter().enumerate() {
            if !is_hex(&h.id, 32)
                || !clean(&h.name, MAX_NAME)
                || h.relay.as_ref().is_some_and(|r| !origin_ok(r))
                || h.watch.as_ref().is_some_and(|w| !is_hex(w, 32))
                || h.failure.as_ref().is_some_and(|f| !machine(f, MAX_FAILURE))
            {
                return Err("host entry");
            }
            if self.hosts[..i].iter().any(|o| o.id == h.id) {
                return Err("host twice");
            }
        }
        Ok(())
    }

    /// Parses and checks the file's bytes.
    pub fn from_json(b: &[u8]) -> Result<Self, StateError> {
        if b.len() > PUSH_FILE_MAX {
            return Err(StateError::Damaged("over 64 KiB"));
        }
        if !hermitty_relay_client::answers::json_shape_ok(b, 4) {
            return Err(StateError::Damaged("not strict JSON"));
        }
        let f: Self = serde_json::from_slice(b).map_err(|_| StateError::Damaged("bad JSON"))?;
        f.check().map_err(StateError::Damaged)?;
        Ok(f)
    }

    /// The file's bytes (checked first).
    pub fn to_json(&self) -> Result<Vec<u8>, StateError> {
        self.check().map_err(StateError::Damaged)?;
        let b = serde_json::to_vec(self).map_err(|_| StateError::Damaged("encoding"))?;
        if b.len() > PUSH_FILE_MAX {
            return Err(StateError::Damaged("over 64 KiB"));
        }
        Ok(b)
    }

    /// Loads `<state_dir>/mobile/push.json`; a missing file is an empty
    /// one.
    pub fn load(state_dir: &Path) -> Result<Self, StateError> {
        match files::read(&files::path(state_dir, PUSH_FILE), PUSH_FILE_MAX) {
            Ok(None) => Ok(Self::default()),
            Ok(Some(b)) => Self::from_json(&b),
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                Err(StateError::Damaged("not a regular file within its cap"))
            }
            Err(e) => Err(StateError::Io(e)),
        }
    }

    /// Writes it atomically.
    pub fn save(&self, state_dir: &Path) -> Result<(), StateError> {
        let b = self.to_json()?;
        files::write_atomic(&files::path(state_dir, PUSH_FILE), &b).map_err(StateError::Io)
    }

    /// The host entry of `id`.
    #[must_use]
    pub fn host(&self, id: &str) -> Option<&HostEntry> {
        self.hosts.iter().find(|h| h.id == id)
    }

    /// The host entry of `id`, mutable.
    pub fn host_mut(&mut self, id: &str) -> Option<&mut HostEntry> {
        self.hosts.iter_mut().find(|h| h.id == id)
    }

    /// The relay entry of `origin`.
    #[must_use]
    pub fn relay(&self, origin: &str) -> Option<&RelayEntry> {
        self.relays.iter().find(|r| r.url == origin)
    }

    /// The relay entry of `origin`, mutable.
    pub fn relay_mut(&mut self, origin: &str) -> Option<&mut RelayEntry> {
        self.relays.iter_mut().find(|r| r.url == origin)
    }

    /// Every distinct `push_id` held.
    #[must_use]
    pub fn push_ids(&self) -> Vec<[u8; 16]> {
        let mut out: Vec<[u8; 16]> = Vec::new();
        for r in &self.relays {
            if let Some(id) = hermitty_relay_client::encoding::hex_decode::<16>(&r.push_id)
                && !out.contains(&id)
            {
                out.push(id);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> PushFile {
        PushFile {
            v: 1,
            seq: 7,
            current: Some(Current {
                provider: "fake".into(),
                token_sha256: "a".repeat(64),
            }),
            relays: vec![RelayEntry {
                url: "https://relay.example".into(),
                push_id: "0".repeat(32),
                provider: "fake".into(),
                token_sha256: "a".repeat(64),
                told: vec!["1".repeat(32)],
                vapid: None,
                inbox_after: 0,
            }],
            hosts: vec![HostEntry {
                id: "1".repeat(32),
                name: "build box".into(),
                epoch: 2,
                push: true,
                relay: Some("https://relay.example".into()),
                watch: Some("2".repeat(32)),
                failure: None,
            }],
        }
    }

    #[test]
    fn round_trips_and_refuses_damage() {
        let f = sample();
        let b = f.to_json().unwrap();
        assert_eq!(PushFile::from_json(&b).unwrap(), f);
        let s = String::from_utf8(b).unwrap();
        for bad in [
            s.replace("\"v\":1", "\"v\":2"),
            s.replace("\"seq\":7", "\"seq\":7,\"extra\":1"),
            s.replace("\"fake\"", "\"pigeon\""),
            s.replace(&"0".repeat(32), &"0".repeat(31)),
            s.replace(&"0".repeat(32), &"A".repeat(32)),
            s.replace("build box", "build\\u0007box"),
            s.replace(
                "https://relay.example\",\"push_id",
                "https://u:p@relay.example\",\"push_id",
            ),
            s.replace("\"epoch\":2", "\"epoch\":-2"),
            s.replace("[{\"id\"", "[{\"id\":\"x\"},{\"id\""),
            "[]".into(),
            String::new(),
        ] {
            assert!(PushFile::from_json(bad.as_bytes()).is_err(), "{bad}");
        }
        let mut twice = sample();
        twice.hosts.push(twice.hosts[0].clone());
        assert!(twice.to_json().is_err());
    }

    #[test]
    fn debug_hides_the_push_id() {
        let f = sample();
        assert!(!format!("{f:?}").contains(&"0".repeat(32)));
    }

    #[test]
    fn loads_missing_as_empty_and_saves() {
        let d = std::env::temp_dir().join(format!("mpush-state-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        assert_eq!(PushFile::load(&d).unwrap(), PushFile::default());
        sample().save(&d).unwrap();
        assert_eq!(PushFile::load(&d).unwrap(), sample());
        assert_eq!(sample().push_ids(), vec![[0; 16]]);
        std::fs::write(files::path(&d, PUSH_FILE), b"{").unwrap();
        assert!(matches!(PushFile::load(&d), Err(StateError::Damaged(_))));
        let _ = std::fs::remove_dir_all(&d);
    }
}
