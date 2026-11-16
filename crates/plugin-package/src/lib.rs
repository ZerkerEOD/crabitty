//! Plugin packages and trust (`docs/specs/plugins.md` section 7).
//!
//! - [`signature`]: minisign-format signatures over a package archive, the
//!   signed [`Statement`](signature::Statement) in the trusted comment,
//!   the project root keys and the endorsed publisher list.
//! - [`rollback`]: install records and the update rules (no silent
//!   downgrade, pinned keys for signed-but-not-endorsed plugins).
//! - [`lockfile`]: the user's `plugins.lock`, pinning every installed
//!   plugin by hash (owner spec 5.6).
//! - [`grants`]: capability grants, as stored, shown and revoked.
//! - [`store`]: the on-disk layout and the installer interface.
//!
//! Nothing here touches the network; the registry client fetches bytes and
//! hands them to this crate.

#![forbid(unsafe_code)]

pub mod grants;
pub mod lockfile;
pub mod rollback;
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
