//! The resolved-config snapshot for fast starts (spec 5.4: "Cache a binary
//! snapshot of resolved config for startup and verify it asynchronously";
//! renderer spec section 11.5).
//!
//! Format: the 8-byte [`SNAPSHOT_MAGIC`], a postcard-encoded header
//! (snapshot format version, [`SCHEMA_VERSION`], the crate version, the
//! sources fingerprint), then the postcard-encoded [`Config`]. Any decode
//! error, trailing byte, version or fingerprint mismatch, or a decoded
//! config that fails [`validate`](crate::validate) means "no snapshot": the
//! caller parses the TOML instead. Nothing here panics on any input.
//!
//! `core::cache` owns the file on disk (with the font records next to the
//! config); it uses [`Sources::fingerprint`] and may embed these bytes or
//! the [`Config`] directly.
//!
//! The fingerprint covers each source file's path, existence, size and
//! modification time (ns) plus the overrides. An edit that keeps both the
//! size and the modification time (possible on file systems with coarse
//! timestamps) is not seen at start; the background re-read after the
//! first frame (section 11.5) catches it and applies it like a hot reload.

use std::path::Path;
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

use crate::{Config, SCHEMA_VERSION, Sources};

/// First 8 bytes of a snapshot.
pub const SNAPSHOT_MAGIC: [u8; 8] = *b"HMTYCF01";

/// Bumped whenever the snapshot encoding changes (independently of the
/// schema version). 4: `[plugin."<id>"]` tables (plugins spec 9.3). 5:
/// `[parking]` and `[jobs]` (background-tasks spec 10).
pub const SNAPSHOT_VERSION: u32 = 5;

/// Snapshots larger than this are not decoded.
const MAX_SNAPSHOT_BYTES: usize = 4 << 20;

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Header {
    snapshot_version: u32,
    schema_version: u32,
    app_version: String,
    fingerprint: u64,
}

impl Header {
    fn current(fingerprint: u64) -> Self {
        Self {
            snapshot_version: SNAPSHOT_VERSION,
            schema_version: SCHEMA_VERSION,
            app_version: env!("CARGO_PKG_VERSION").to_owned(),
            fingerprint,
        }
    }
}

/// Encodes `config` with the fingerprint of the sources it was loaded
/// from.
pub fn encode_snapshot(sources_fingerprint: u64, config: &Config) -> Vec<u8> {
    // Serialising these types into a Vec cannot fail (no unsupported
    // types); an empty result would only be ignored by `decode_snapshot`.
    postcard::to_extend(
        &Header::current(sources_fingerprint),
        SNAPSHOT_MAGIC.to_vec(),
    )
    .and_then(|v| postcard::to_extend(config, v))
    .unwrap_or_default()
}

/// Decodes a snapshot; `None` unless it is intact, from this build's
/// schema and snapshot format, for `sources_fingerprint`, and valid.
pub fn decode_snapshot(bytes: &[u8], sources_fingerprint: u64) -> Option<Config> {
    if bytes.len() > MAX_SNAPSHOT_BYTES {
        return None;
    }
    let rest = bytes.strip_prefix(&SNAPSHOT_MAGIC)?;
    let (header, rest) = postcard::take_from_bytes::<Header>(rest).ok()?;
    if header != Header::current(sources_fingerprint) {
        return None;
    }
    let (config, rest) = postcard::take_from_bytes::<Config>(rest).ok()?;
    if !rest.is_empty() || crate::validate(&config).is_err() {
        return None;
    }
    Some(config)
}

impl Sources {
    /// A fingerprint of everything the loaded config depends on: each
    /// source file's path, existence, size and modification time, the
    /// overrides, the system appearance, and the state of each theme file
    /// in the user theme directory. Reads file metadata and that one
    /// directory listing only. Stable across runs of the same
    /// build (FNV-1a, not the randomised std hasher).
    pub fn fingerprint(&self) -> u64 {
        let mut h = Fnv::new();
        h.u64(u64::from(SCHEMA_VERSION));
        for (tag, path) in [(1u8, &self.system), (2, &self.user)] {
            h.bytes(&[tag]);
            if let Some(path) = path {
                h.bytes(&[1]);
                file_state(&mut h, path);
            } else {
                h.bytes(&[0]);
            }
        }
        h.u64(self.overrides.len() as u64);
        for o in &self.overrides {
            h.u64(o.len() as u64);
            h.bytes(o.as_bytes());
        }
        // Themes (daily-driver spec 9.2): the appearance, whether the user
        // theme directory exists, and the state of each theme file in it
        // (metadata only; no theme is read or parsed). Which theme is
        // active is decided by the files above, so every candidate counts.
        h.bytes(&[match self.prefers_dark {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        }]);
        let dir_exists = self.theme_dir().as_deref().is_some_and(Path::is_dir);
        h.bytes(&[u8::from(dir_exists)]);
        let themes = if dir_exists {
            self.theme_files()
        } else {
            Vec::new()
        };
        h.u64(themes.len() as u64);
        for t in &themes {
            file_state(&mut h, t);
        }
        h.0
    }
}

fn file_state(h: &mut Fnv, path: &Path) {
    let raw = path.as_os_str().as_encoded_bytes();
    h.u64(raw.len() as u64);
    h.bytes(raw);
    match std::fs::metadata(path) {
        Ok(m) => {
            h.bytes(&[1]);
            h.u64(m.len());
            let mtime = m
                .modified()
                .ok()
                .map(|t| match t.duration_since(UNIX_EPOCH) {
                    Ok(d) => d.as_nanos() as i128,
                    Err(e) => -(e.duration().as_nanos() as i128),
                });
            match mtime {
                Some(ns) => {
                    h.bytes(&[1]);
                    h.bytes(&ns.to_le_bytes());
                }
                None => h.bytes(&[0]),
            }
        }
        Err(e) => {
            h.bytes(&[0]);
            // "Missing" and "unreadable" fingerprint differently.
            h.bytes(&[u8::from(e.kind() == std::io::ErrorKind::NotFound)]);
        }
    }
}

/// 64-bit FNV-1a.
struct Fnv(u64);

impl Fnv {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    fn bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    fn u64(&mut self, v: u64) {
        self.bytes(&v.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_header(header: &Header, config: &Config) -> Vec<u8> {
        let mut out = SNAPSHOT_MAGIC.to_vec();
        out.extend(postcard::to_allocvec(header).unwrap());
        out.extend(postcard::to_allocvec(config).unwrap());
        out
    }

    #[test]
    fn layout_is_magic_header_config() {
        let c = Config::default();
        assert_eq!(encode_snapshot(9, &c), with_header(&Header::current(9), &c));
    }

    #[test]
    fn other_schema_version_is_ignored() {
        let c = Config::default();
        let mut h = Header::current(5);
        h.schema_version = SCHEMA_VERSION + 1;
        assert_eq!(decode_snapshot(&with_header(&h, &c), 5), None);
        let mut h = Header::current(5);
        h.snapshot_version = SNAPSHOT_VERSION + 1;
        assert_eq!(decode_snapshot(&with_header(&h, &c), 5), None);
        let mut h = Header::current(5);
        h.app_version = "0.0.0-other".into();
        assert_eq!(decode_snapshot(&with_header(&h, &c), 5), None);
        assert_eq!(
            decode_snapshot(&with_header(&Header::current(5), &c), 5),
            Some(c)
        );
    }

    #[test]
    fn wrong_magic_is_ignored() {
        let mut b = encode_snapshot(1, &Config::default());
        b[0] ^= 1;
        assert_eq!(decode_snapshot(&b, 1), None);
    }

    #[test]
    fn fnv_known_values() {
        // Published FNV-1a 64 test vectors.
        let mut h = Fnv::new();
        h.bytes(b"");
        assert_eq!(h.0, 0xcbf29ce484222325);
        let mut h = Fnv::new();
        h.bytes(b"a");
        assert_eq!(h.0, 0xaf63dc4c8601ec8c);
        let mut h = Fnv::new();
        h.bytes(b"foobar");
        assert_eq!(h.0, 0x85944171f73967e8);
    }

    #[test]
    fn random_bytes_never_panic() {
        let mut rng = crate::fuzz::Rng(0x5eed);
        let good = encode_snapshot(3, &Config::default());
        for _ in 0..20_000 {
            let len = (rng.next() % 300) as usize;
            let mut b: Vec<u8> = if rng.next().is_multiple_of(2) {
                SNAPSHOT_MAGIC.to_vec()
            } else {
                Vec::new()
            };
            b.extend((0..len).map(|_| rng.next() as u8));
            if let Some(c) = decode_snapshot(&b, 3) {
                assert!(crate::validate(&c).is_ok());
            }
            let mut m = good.clone();
            let i = (rng.next() as usize) % m.len();
            m[i] = rng.next() as u8;
            if let Some(c) = decode_snapshot(&m, 3) {
                assert!(crate::validate(&c).is_ok());
            }
        }
    }
}
