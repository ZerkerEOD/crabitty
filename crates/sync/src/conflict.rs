//! The conflict rules of spec 11.5 as pure functions (no TOML merge; per
//! blob; "the remote version wins and the local one is kept as a conflict
//! copy"):
//!
//! 1. [`plan`] compares a blob's record (11.2), the local plaintext's hash
//!    and the version the server lists, and says what to do: nothing,
//!    upload with which `If-Version`, fetch, delete remotely, or refuse a
//!    rollback.
//! 2. After a fetch (planned, or after a `PUT` lost its compare-and-swap),
//!    [`resolve_fetched`] decides between recording an equal file, applying
//!    the remote version, and applying it while keeping the local file as
//!    a conflict copy named by [`conflict_copy_name`].
//!
//! Hashes are SHA-256 of the synced plaintext (for the config, of its
//! synced form, [`crate::strip_excluded`]). Never does a rule drop the
//! local side's last version silently: a local change is either uploaded,
//! equal to the remote, or saved as a conflict copy.

use crate::BlobRecord;

/// What to do with one blob.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plan {
    /// Both sides agree (or neither has the blob).
    InSync,
    /// Upload the local plaintext with this `If-Version`. A `409` answers
    /// the server's version: fetch it and [`resolve_fetched`].
    Upload {
        /// The `If-Version` to send.
        cas: u64,
    },
    /// The server has a newer version: fetch it and [`resolve_fetched`].
    Fetch,
    /// The local file was deleted and nobody changed the blob since: delete
    /// it on the server with this `If-Version`.
    DeleteRemote {
        /// The `If-Version` to send.
        cas: u64,
    },
    /// The server no longer lists a blob this device shared and did not
    /// change: another device deleted it (or the server withholds it,
    /// which is not detectable, ADR 0113 N4). The agent decides; a local
    /// file is never deleted on the server's word alone.
    RemoteGone,
    /// The server lists a version below the highest seen: refused and
    /// reported (11.1), never applied.
    Rollback {
        /// The highest version seen.
        seen: u64,
        /// The version offered.
        offered: u64,
    },
}

/// What to do with a fetched remote version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resolution {
    /// The local file already has the remote content: record it as
    /// shared, write nothing.
    Equal,
    /// The local file did not change since the last shared version (or is
    /// absent): apply the remote version.
    Apply,
    /// Both changed: apply the remote version and keep the local file
    /// beside it as a conflict copy ([`conflict_copy_name`]); tell the
    /// user.
    ApplyKeepingLocalCopy,
}

/// The plan for one blob: `rec` its record (`None`: never seen), `local`
/// the hash of the local plaintext (`None`: no local file), `remote` the
/// version the server lists (`None`: not listed).
#[must_use]
pub fn plan(rec: Option<&BlobRecord>, local: Option<[u8; 32]>, remote: Option<u64>) -> Plan {
    let seen = rec.map_or(0, |r| r.version);
    let base = rec.and_then(|r| r.applied);
    match remote {
        Some(v) if v < seen => Plan::Rollback { seen, offered: v },
        Some(v) if v > seen => Plan::Fetch,
        Some(v) => match (local, base) {
            (Some(l), Some(b)) if l == b => Plan::InSync,
            (Some(_), _) => Plan::Upload { cas: v },
            (None, Some(_)) => Plan::DeleteRemote { cas: v },
            (None, None) => Plan::Fetch,
        },
        None => match (local, base) {
            (None, _) => Plan::InSync,
            (Some(l), Some(b)) if l == b && seen > 0 => Plan::RemoteGone,
            // A new file, or a changed one whose blob is gone: (re-)create.
            // After a delete the server answers `409` with the tombstone's
            // version, which the next upload uses.
            (Some(_), _) => Plan::Upload { cas: seen },
        },
    }
}

/// The resolution of a fetched remote version whose plaintext hashes to
/// `remote`, given the record's last shared hash and the local file's.
#[must_use]
pub fn resolve_fetched(
    rec: Option<&BlobRecord>,
    local: Option<[u8; 32]>,
    remote: [u8; 32],
) -> Resolution {
    let base = rec.and_then(|r| r.applied);
    match local {
        None => Resolution::Apply,
        Some(l) if l == remote => Resolution::Equal,
        Some(l) if Some(l) == base => Resolution::Apply,
        Some(_) => Resolution::ApplyKeepingLocalCopy,
    }
}

/// `<name>.conflict-<UTC time>` (11.5), the time as `YYYYMMDDTHHMMSSZ`
/// from Unix milliseconds: for example `config.toml.conflict-
/// 20261117T093000Z`.
#[must_use]
pub fn conflict_copy_name(file_name: &str, unix_ms: u64) -> String {
    let secs = unix_ms / 1000;
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let (y, m, d) = civil_from_days(days);
    format!(
        "{file_name}.conflict-{y:04}{m:02}{d:02}T{:02}{:02}{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// The proleptic Gregorian date of a day count since 1970-01-01 (the
/// public-domain "days from civil" inverse by Howard Hinnant).
fn civil_from_days(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(version: u64, applied: Option<[u8; 32]>) -> BlobRecord {
        BlobRecord {
            logical: "config".into(),
            id: [1; 16],
            version,
            applied,
            uploaded: None,
        }
    }

    const A: [u8; 32] = [0xa; 32];
    const B: [u8; 32] = [0xb; 32];
    const C: [u8; 32] = [0xc; 32];

    #[test]
    fn plans() {
        // New blob on this device only.
        assert_eq!(plan(None, Some(A), None), Plan::Upload { cas: 0 });
        // On the server only.
        assert_eq!(plan(None, None, Some(1)), Plan::Fetch);
        // Neither.
        assert_eq!(plan(None, None, None), Plan::InSync);
        // Shared and unchanged.
        assert_eq!(plan(Some(&rec(2, Some(A))), Some(A), Some(2)), Plan::InSync);
        // Local change.
        assert_eq!(
            plan(Some(&rec(2, Some(A))), Some(B), Some(2)),
            Plan::Upload { cas: 2 }
        );
        // Remote change (with or without a local one): fetch, then resolve.
        assert_eq!(plan(Some(&rec(2, Some(A))), Some(A), Some(3)), Plan::Fetch);
        assert_eq!(plan(Some(&rec(2, Some(A))), Some(B), Some(3)), Plan::Fetch);
        // Rollback.
        assert_eq!(
            plan(Some(&rec(5, Some(A))), Some(A), Some(4)),
            Plan::Rollback {
                seen: 5,
                offered: 4
            }
        );
        // Local deletion.
        assert_eq!(
            plan(Some(&rec(2, Some(A))), None, Some(2)),
            Plan::DeleteRemote { cas: 2 }
        );
        // Gone on the server, unchanged here.
        assert_eq!(
            plan(Some(&rec(2, Some(A))), Some(A), None),
            Plan::RemoteGone
        );
        // Gone on the server, changed here: re-create (409 tells the version).
        assert_eq!(
            plan(Some(&rec(2, Some(A))), Some(B), None),
            Plan::Upload { cas: 2 }
        );
        // A record never shared (version 0) with a local file: create.
        assert_eq!(
            plan(Some(&rec(0, None)), Some(A), None),
            Plan::Upload { cas: 0 }
        );
    }

    #[test]
    fn resolutions() {
        assert_eq!(resolve_fetched(None, None, A), Resolution::Apply);
        assert_eq!(resolve_fetched(None, Some(A), A), Resolution::Equal);
        assert_eq!(
            resolve_fetched(None, Some(B), A),
            Resolution::ApplyKeepingLocalCopy
        );
        let r = rec(2, Some(A));
        assert_eq!(resolve_fetched(Some(&r), Some(A), B), Resolution::Apply);
        assert_eq!(resolve_fetched(Some(&r), Some(B), B), Resolution::Equal);
        assert_eq!(
            resolve_fetched(Some(&r), Some(C), B),
            Resolution::ApplyKeepingLocalCopy
        );
    }

    #[test]
    fn copy_names() {
        assert_eq!(
            conflict_copy_name("config.toml", 0),
            "config.toml.conflict-19700101T000000Z"
        );
        // 2026-11-17T09:30:05Z.
        assert_eq!(
            conflict_copy_name("dark.toml", 1_794_907_805_123),
            "dark.toml.conflict-20261117T093005Z"
        );
        // 2024-02-29T23:59:59Z (a leap day).
        assert_eq!(
            conflict_copy_name("x", 1_709_251_199_000),
            "x.conflict-20240229T235959Z"
        );
    }
}
