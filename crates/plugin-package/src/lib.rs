//! Plugin packages and trust (`docs/specs/plugins.md` section 7).
//!
//! - [`archive`]: the package format (gzip-compressed ustar) and its
//!   hostile-input reader with hard limits, and the writer.
//! - [`signature`]: minisign-format signatures over a package archive, the
//!   signed [`Statement`](signature::Statement) in the trusted comment,
//!   the project root keys and the endorsed publisher list.
//! - [`sign`]: making those signatures (`+plugin sign`).
//! - [`rollback`]: install records and the update rules (no silent
//!   downgrade, pinned keys for signed-but-not-endorsed plugins).
//! - [`lockfile`]: the user's `plugins.lock`, pinning every installed
//!   plugin by hash (owner spec 5.6).
//! - [`grants`]: capability grants, as stored, shown and revoked, and the
//!   capability-use log.
//! - [`store`]: the on-disk layout and the installer interface;
//!   [`installer`]: its implementation.
//!
//! Nothing here touches the network; the registry client fetches bytes and
//! hands them to this crate.

#![forbid(unsafe_code)]

pub mod archive;
pub mod fsutil;
pub mod grants;
pub mod installer;
pub mod lockfile;
pub mod rollback;
pub mod sign;
pub mod signature;
pub mod store;

/// Lower-case hex of bytes.
pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// Seconds since the Unix epoch (0 if the clock is before it).
pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
