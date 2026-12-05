//! The access log (spec 16.5): JSON lines with a SHA-256 hash chain,
//! signed checkpoints, `--verify-log`, retention (spec 18.5).
//!
//! Owner: WP-PERSIST (spec 26.3).
//!
//! `<state>/sessiond/access.log` holds the current month (UTC);
//! `access.log.YYYY-MM[.N]` the earlier ones (rotated when the month
//! changes, or early at [`ROTATE_BYTES`]). Every file is 0600 and checked
//! like the layout files (no symbolic links, ours, no group or other
//! bits).
//!
//! Each line is one JSON object with `seq` (0, 1, 2, … across files),
//! `time_ms`, `prev` (the SHA-256 of the previous line's exact bytes, hex;
//! all zeros for the first) and exactly one of:
//! - `access`: an [`AccessRecord`] (action, session, client kind, role,
//!   transport, peer pid and uid, SSH client address, short detail);
//! - `checkpoint`: after every [`CHECKPOINT_EVERY`] records, daily, and
//!   when old files are deleted; signed with the daemon identity (spec
//!   18.4: created on this first need) over [`checkpoint_message`], or
//!   `unsigned` with the reason (no key store, keyring locked);
//! - `gap`: records lost because the writer's queue was full.
//!
//! Because a line's hash covers its `prev`, changing, dropping, inserting
//! or reordering a line breaks every later link; a signed checkpoint makes
//! everything before it tamper-evident once the log or the checkpoint has
//! been exported (ADR 0113: same-user software can rewrite the whole
//! chain locally). Retention (spec 18.5): files whose month ended more than
//! [`RETENTION_DAYS`] ago are deleted after a `retention` checkpoint naming
//! the deleted range (files, first and last `seq`, last hash), so the
//! remaining log still verifies from its first line.

use std::fs::File;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crabitty_crypto::{HashChain, Identity, KeyStore, PublicKey, SIGNATURE_LEN};
use crabitty_session_proto::msg::{ClientKind, LogVerdict, Role};
use crabitty_session_proto::text::{HOST_LABEL_MAX, MESSAGE_MAX, sanitize};
use crabitty_session_transport::PeerKind;
use serde::{Deserialize, Serialize};

use crate::msg::{AccessAction, AccessRecord};
use crate::persist::{
    DAY_MS, PersistError, SESSIOND_DIR, ensure_private_dir, io_err, open_private_append,
    read_private,
};

/// The current file's name.
pub const LOG_NAME: &str = "access.log";
/// A checkpoint after this many records.
pub const CHECKPOINT_EVERY: u64 = 1000;
/// And at least daily when records were added.
pub const CHECKPOINT_INTERVAL_MS: u64 = DAY_MS;
/// Files whose month ended this many days ago are deleted (spec 18.5).
pub const RETENTION_DAYS: u64 = 90;
/// The current file is rotated early past this size.
pub const ROTATE_BYTES: u64 = 64 << 20;
/// Largest file read back.
pub const LOG_FILE_MAX: usize = 128 << 20;
/// Longest line accepted.
pub const LINE_MAX: usize = 16 << 10;
/// Longest `detail` written.
pub const DETAIL_MAX: usize = 256;
/// The key-store name of the daemon identity (spec 18.4); the service is
/// [`identity_service`]. The relay agent (WP-RELAYD) uses the same entry.
pub const IDENTITY_NAME: &str = "sessiond-identity";

/// The key-store service of the daemon identity.
#[must_use]
pub fn identity_service() -> &'static str {
    crabitty_brand::APP_ID
}

/// The domain-separation prefix of [`checkpoint_message`].
fn checkpoint_context() -> String {
    format!(
        "{}-access-log-checkpoint-v1",
        crabitty_brand::PROTOCOL_CONTEXT
    )
}

// ------------------------------------------------------------------ JSON

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ActionJson {
    New,
    Attach,
    Detach,
    Resume,
    Kill,
    Rename,
    KillServer,
    Enroll,
    Watch,
    Refused,
    Pair,
    Revoke,
    RoleChange,
    DeviceKeyRotate,
    DaemonKeyRotate,
    BindChange,
    GrantDeposit,
    AuthFailureSummary,
    Dial,
    ManagedApply,
    DeviceLeave,
    Promote,
    ControlOpen,
    ControlClose,
    ControlSend,
    ControlRun,
    ControlCapture,
    ControlRefused,
    /// Read only: written by the daemon before writes stopped being held
    /// for a person (a log from then must keep verifying).
    ControlHeld,
    ControlKick,
    PluginWrite,
    PluginRead,
    TokenMint,
    TokenRevoke,
    TokenExpired,
    ShareAllow,
    ShareDeny,
    ShareSocket,
    ShareRefused,
    Peek,
    Moved,
}

impl From<AccessAction> for ActionJson {
    fn from(a: AccessAction) -> Self {
        match a {
            AccessAction::New => Self::New,
            AccessAction::Attach => Self::Attach,
            AccessAction::Detach => Self::Detach,
            AccessAction::Resume => Self::Resume,
            AccessAction::Kill => Self::Kill,
            AccessAction::Rename => Self::Rename,
            AccessAction::KillServer => Self::KillServer,
            AccessAction::Enroll => Self::Enroll,
            AccessAction::Watch => Self::Watch,
            AccessAction::Refused => Self::Refused,
            AccessAction::Pair => Self::Pair,
            AccessAction::Revoke => Self::Revoke,
            AccessAction::RoleChange => Self::RoleChange,
            AccessAction::DeviceKeyRotate => Self::DeviceKeyRotate,
            AccessAction::DaemonKeyRotate => Self::DaemonKeyRotate,
            AccessAction::BindChange => Self::BindChange,
            AccessAction::GrantDeposit => Self::GrantDeposit,
            AccessAction::AuthFailureSummary => Self::AuthFailureSummary,
            AccessAction::Dial => Self::Dial,
            AccessAction::ManagedApply => Self::ManagedApply,
            AccessAction::DeviceLeave => Self::DeviceLeave,
            AccessAction::Promote => Self::Promote,
            AccessAction::ControlOpen => Self::ControlOpen,
            AccessAction::ControlClose => Self::ControlClose,
            AccessAction::ControlSend => Self::ControlSend,
            AccessAction::ControlRun => Self::ControlRun,
            AccessAction::ControlCapture => Self::ControlCapture,
            AccessAction::ControlRefused => Self::ControlRefused,
            AccessAction::ControlKick => Self::ControlKick,
            AccessAction::PluginWrite => Self::PluginWrite,
            AccessAction::PluginRead => Self::PluginRead,
            AccessAction::TokenMint => Self::TokenMint,
            AccessAction::TokenRevoke => Self::TokenRevoke,
            AccessAction::TokenExpired => Self::TokenExpired,
            AccessAction::ShareAllow => Self::ShareAllow,
            AccessAction::ShareDeny => Self::ShareDeny,
            AccessAction::ShareSocket => Self::ShareSocket,
            AccessAction::ShareRefused => Self::ShareRefused,
            AccessAction::Peek => Self::Peek,
            AccessAction::Moved => Self::Moved,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ClientKindJson {
    Gui,
    Tui,
    Ctl,
    Mobile,
    Test,
}

impl From<ClientKind> for ClientKindJson {
    fn from(k: ClientKind) -> Self {
        match k {
            ClientKind::Gui => Self::Gui,
            ClientKind::Tui => Self::Tui,
            ClientKind::Ctl => Self::Ctl,
            ClientKind::Mobile => Self::Mobile,
            ClientKind::Test => Self::Test,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RoleJson {
    ReadWrite,
    ReadOnly,
}

impl From<Role> for RoleJson {
    fn from(r: Role) -> Self {
        match r {
            Role::ReadWrite => Self::ReadWrite,
            Role::ReadOnly => Self::ReadOnly,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum TransportJson {
    Local,
    Ssh,
    Tls,
    Broker,
    Shared,
}

impl From<PeerKind> for TransportJson {
    fn from(k: PeerKind) -> Self {
        match k {
            PeerKind::Local => Self::Local,
            PeerKind::Ssh => Self::Ssh,
            PeerKind::Tls => Self::Tls,
            PeerKind::Broker => Self::Broker,
            PeerKind::Shared => Self::Shared,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AccessJson {
    action: ActionJson,
    #[serde(default)]
    session: Option<u64>,
    #[serde(default)]
    client_kind: Option<ClientKindJson>,
    #[serde(default)]
    role: Option<RoleJson>,
    transport: TransportJson,
    #[serde(default)]
    pid: Option<u32>,
    #[serde(default)]
    uid: Option<u32>,
    #[serde(default)]
    bridge_addr: Option<String>,
    #[serde(default)]
    detail: Option<String>,
    // Records about a control attachment (session-control spec 8). Left
    // out of the line when unset, so the lines of every other action are
    // byte for byte what they were.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    control: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pane: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rows: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    calls: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sha256: Option<String>,
    // `approval`, `approver` and `replay_of` are only read: a daemon from
    // before writes stopped being held for a person wrote them, and a log
    // from then must keep verifying. Nothing writes them now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    approval: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    approver: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rights: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text_cut: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    replay_of: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plugin: Option<String>,
}

/// Longest `token` and `rights` written.
const CONTROL_NAME_MAX: usize = 64;
/// Longest `plugin` written (the longest plugin id).
const PLUGIN_ID_MAX: usize = 255;
/// Most characters of `text` written. The daemon keeps the first 2048
/// bytes of what was typed, which is never more characters than this; a
/// longer text is cut again here, so that a line stays within
/// [`LINE_MAX`] whatever a caller hands over (a character takes at most
/// six bytes of a JSON string).
pub const CONTROL_TEXT_MAX: usize = 2048;

/// The text a program typed, as the log keeps it. JSON escapes the
/// control characters below U+0020 itself. The others that could change
/// what a terminal shows when somebody prints the log (DEL, the C1
/// controls, the direction marks) are replaced by U+FFFD; the record's
/// SHA-256 is of the bytes as they were.
fn control_text(t: &str) -> String {
    t.chars()
        .take(CONTROL_TEXT_MAX)
        .map(|c| {
            if c >= '\u{7f}' && crabitty_session_proto::text::is_forbidden(c) {
                char::REPLACEMENT_CHARACTER
            } else {
                c
            }
        })
        .collect()
}

impl From<&AccessRecord> for AccessJson {
    fn from(r: &AccessRecord) -> Self {
        let c = r.control.as_deref();
        // A record about a token names no control attachment.
        let about_token = matches!(
            r.action,
            AccessAction::TokenMint | AccessAction::TokenRevoke | AccessAction::TokenExpired
        );
        Self {
            action: r.action.into(),
            session: r.session.map(|s| s.0),
            client_kind: r.client_kind.map(Into::into),
            role: r.role.map(Into::into),
            transport: r.transport.into(),
            pid: r.pid,
            uid: r.uid,
            bridge_addr: r
                .bridge_addr
                .as_deref()
                .map(|a| sanitize(a, HOST_LABEL_MAX)),
            detail: r.detail.as_deref().map(|d| sanitize(d, DETAIL_MAX)),
            // Nor does a record about a plugin of the daemon.
            control: c
                .filter(|c| c.plugin.is_none())
                .map(|c| c.control)
                .filter(|_| !about_token),
            pane: c.and_then(|c| c.pane),
            bytes: c.and_then(|c| c.bytes),
            rows: c.and_then(|c| c.rows),
            calls: c.and_then(|c| c.calls),
            sha256: c.and_then(|c| c.sha256.as_deref()).map(|h| sanitize(h, 64)),
            approval: None,
            approver: None,
            token: c
                .and_then(|c| c.token.as_deref())
                .map(|t| sanitize(t, CONTROL_NAME_MAX)),
            rights: c
                .and_then(|c| c.rights.as_deref())
                .map(|t| sanitize(t, CONTROL_NAME_MAX)),
            text: c.and_then(|c| c.text.as_deref()).map(control_text),
            text_cut: c.and_then(|c| c.text_cut),
            replay_of: None,
            plugin: c
                .and_then(|c| c.plugin.as_deref())
                .map(|p| sanitize(p, PLUGIN_ID_MAX)),
        }
    }
}

/// Why a checkpoint was written.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointReason {
    /// [`CHECKPOINT_EVERY`] records since the last one.
    Count,
    /// A day since the last one.
    Daily,
    /// Old files are about to be deleted (retention).
    Retention,
}

impl CheckpointReason {
    fn byte(self) -> u8 {
        match self {
            Self::Count => 1,
            Self::Daily => 2,
            Self::Retention => 3,
        }
    }
}

/// A range of records deleted by retention.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeletedRange {
    /// The file names.
    pub files: Vec<String>,
    /// First `seq` deleted.
    pub first_seq: u64,
    /// Last `seq` deleted.
    pub last_seq: u64,
    /// SHA-256 of the last deleted line (hex): the `prev` of the first
    /// line kept.
    pub last_hash: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckpointJson {
    reason: CheckpointReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    deleted: Option<DeletedRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    public: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sig: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unsigned: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GapJson {
    dropped: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Line {
    seq: u64,
    time_ms: u64,
    prev: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    access: Option<AccessJson>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    checkpoint: Option<CheckpointJson>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    gap: Option<GapJson>,
}

impl Line {
    fn kinds(&self) -> usize {
        usize::from(self.access.is_some())
            + usize::from(self.checkpoint.is_some())
            + usize::from(self.gap.is_some())
    }
}

fn hex(b: &[u8]) -> String {
    const D: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(b.len() * 2);
    for &x in b {
        s.push(char::from(D[usize::from(x >> 4)]));
        s.push(char::from(D[usize::from(x & 15)]));
    }
    s
}

fn unhex<const N: usize>(s: &str) -> Option<[u8; N]> {
    let b = s.as_bytes();
    if b.len() != N * 2 {
        return None;
    }
    let d = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    let mut out = [0u8; N];
    for (i, o) in out.iter_mut().enumerate() {
        *o = d(b[2 * i])? << 4 | d(b[2 * i + 1])?;
    }
    Some(out)
}

/// The bytes a checkpoint signs: the context, a zero byte, `seq`,
/// `time_ms` (u64 big-endian), the chain head before the checkpoint (32
/// bytes), the reason (1 count, 2 daily, 3 retention), then 0, or 1 and
/// the deleted range (`first_seq`, `last_seq`, the last hash, the number
/// of files as u32 and each name as a u32 length and its bytes).
#[must_use]
pub fn checkpoint_message(
    seq: u64,
    time_ms: u64,
    prev: &[u8; 32],
    reason: CheckpointReason,
    deleted: Option<&DeletedRange>,
) -> Vec<u8> {
    let mut m = checkpoint_context().into_bytes();
    m.push(0);
    m.extend_from_slice(&seq.to_be_bytes());
    m.extend_from_slice(&time_ms.to_be_bytes());
    m.extend_from_slice(prev);
    m.push(reason.byte());
    match deleted {
        None => m.push(0),
        Some(d) => {
            m.push(1);
            m.extend_from_slice(&d.first_seq.to_be_bytes());
            m.extend_from_slice(&d.last_seq.to_be_bytes());
            m.extend_from_slice(&unhex::<32>(&d.last_hash).unwrap_or([0; 32]));
            m.extend_from_slice(
                &u32::try_from(d.files.len())
                    .unwrap_or(u32::MAX)
                    .to_be_bytes(),
            );
            for f in &d.files {
                m.extend_from_slice(&u32::try_from(f.len()).unwrap_or(u32::MAX).to_be_bytes());
                m.extend_from_slice(f.as_bytes());
            }
        }
    }
    m
}

// ------------------------------------------------------------------ time

/// (year, month 1..=12) of days since 1970-01-01 (proleptic Gregorian).
fn civil_from_days(z: i64) -> (i64, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, u32::try_from(m).unwrap_or(1))
}

/// Days since 1970-01-01 of the first of a month.
fn days_from_civil(y: i64, m: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(m);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The UTC month of a time.
fn month_of(ms: u64) -> (i64, u32) {
    civil_from_days(i64::try_from(ms / DAY_MS).unwrap_or(i64::MAX / 2))
}

/// The start of the month after `(y, m)`, in ms.
fn next_month_start_ms(y: i64, m: u32) -> u64 {
    let (y, m) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
    u64::try_from(days_from_civil(y, m))
        .unwrap_or(0)
        .saturating_mul(DAY_MS)
}

// ------------------------------------------------------------------ files

/// A rotated file's sort key from its name: `access.log.YYYY-MM` or
/// `access.log.YYYY-MM.N` (N of 1 to 4 digits).
fn rotated_key(name: &str) -> Option<(i64, u32, u32)> {
    let rest = name.strip_prefix(LOG_NAME)?.strip_prefix('.')?;
    let (ym, n) = match rest.split_once('.') {
        Some((ym, n)) => (ym, Some(n)),
        None => (rest, None),
    };
    let b = ym.as_bytes();
    if b.len() != 7 || b[4] != b'-' {
        return None;
    }
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    if !digits(&ym[..4]) || !digits(&ym[5..]) {
        return None;
    }
    let y: i64 = ym[..4].parse().ok()?;
    let m: u32 = ym[5..].parse().ok()?;
    if !(1..=12).contains(&m) {
        return None;
    }
    let n = match n {
        None => 0,
        Some(n) if digits(n) && n.len() <= 4 && !n.starts_with('0') => n.parse().ok()?,
        Some(_) => return None,
    };
    Some((y, m, n))
}

/// Rotated files, oldest first.
fn rotated_files(dir: &Path) -> Vec<(String, (i64, u32, u32))> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut v: Vec<_> = rd
        .take(crate::persist::SCAN_MAX)
        .filter_map(|e| {
            let name = e.ok()?.file_name().into_string().ok()?;
            let k = rotated_key(&name)?;
            Some((name, k))
        })
        .collect();
    v.sort_by_key(|(_, k)| *k);
    v
}

/// The lines of a file: complete lines, and whether the last one lacked
/// its newline (a torn write).
fn split_lines(b: &[u8]) -> (Vec<&[u8]>, bool) {
    let mut lines: Vec<&[u8]> = b.split(|c| *c == b'\n').collect();
    let torn = !lines.last().is_some_and(|l| l.is_empty());
    if !torn {
        lines.pop();
    }
    (lines, torn)
}

/// What the end of a file says about the chain.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Tail {
    /// Lines.
    lines: u64,
    /// First line's seq and time, when it parses.
    first_seq: Option<u64>,
    first_time: Option<u64>,
    /// Hash of the last line (raw bytes).
    last_hash: [u8; 32],
    /// The seq the next line takes.
    next_seq: u64,
    /// Time of the last checkpoint, and access lines since it.
    last_checkpoint_ms: Option<u64>,
    since_checkpoint: u64,
    torn: bool,
}

fn tail_of(b: &[u8]) -> Tail {
    let (lines, torn) = split_lines(b);
    let mut t = Tail {
        torn,
        ..Tail::default()
    };
    let mut next: Option<u64> = None;
    for (i, raw) in lines.iter().enumerate() {
        t.lines += 1;
        t.last_hash = crabitty_crypto::sha256(raw);
        let parsed: Option<Line> = (raw.len() <= LINE_MAX)
            .then(|| serde_json::from_slice(raw).ok())
            .flatten();
        match parsed {
            Some(l) => {
                if i == 0 {
                    t.first_seq = Some(l.seq);
                    t.first_time = Some(l.time_ms);
                }
                next = Some(l.seq.saturating_add(1));
                if l.checkpoint.is_some() {
                    t.last_checkpoint_ms = Some(l.time_ms);
                    t.since_checkpoint = 0;
                } else if l.access.is_some() {
                    t.since_checkpoint += 1;
                }
            }
            None => {
                next = Some(next.unwrap_or(0).saturating_add(1));
                t.since_checkpoint += 1;
            }
        }
    }
    t.next_seq = next.unwrap_or(0);
    t
}

// ------------------------------------------------------------------ writer

/// The access log's writer (one thread owns it, spec 3.3).
pub struct AccessLog {
    dir: PathBuf,
    file: File,
    /// Bytes in the current file.
    size: u64,
    /// UTC month of the current file's first line.
    month: Option<(i64, u32)>,
    chain: HashChain,
    next_seq: u64,
    last_checkpoint_ms: u64,
    since_checkpoint: u64,
    store: Option<Arc<dyn KeyStore>>,
    identity: Option<Identity>,
}

impl std::fmt::Debug for AccessLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccessLog")
            .field("dir", &self.dir)
            .field("next_seq", &self.next_seq)
            .finish_non_exhaustive()
    }
}

impl AccessLog {
    /// Opens (or starts) the log in `dir` (`<state>/sessiond`): continues
    /// the chain from the last line of the newest file, terminates a torn
    /// last line with a newline (it stays a bad record for
    /// [`verify_log`]), then applies retention.
    pub fn open(
        dir: &Path,
        store: Option<Arc<dyn KeyStore>>,
        now_ms: u64,
    ) -> Result<Self, PersistError> {
        ensure_private_dir(dir)?;
        let path = dir.join(LOG_NAME);
        let current = match std::fs::symlink_metadata(&path) {
            Ok(_) => read_private(&path, LOG_FILE_MAX)?,
            Err(_) => Vec::new(),
        };
        let cur = tail_of(&current);
        let prior = if cur.lines == 0 {
            match rotated_files(dir).last() {
                Some((name, _)) => tail_of(&read_private(&dir.join(name), LOG_FILE_MAX)?),
                None => Tail::default(),
            }
        } else {
            cur
        };
        let mut file = open_private_append(&path)?;
        let mut size = current.len() as u64;
        if cur.torn {
            file.write_all(b"\n")
                .and_then(|()| file.sync_data())
                .map_err(|e| io_err(&path, &e))?;
            size += 1;
        }
        let mut log = Self {
            dir: dir.to_owned(),
            file,
            size,
            month: cur.first_time.map(month_of).or_else(|| {
                // A file with lines but no readable first one keeps its
                // month unknown: rotate it at the next write.
                (cur.lines > 0).then_some((i64::MIN, 0))
            }),
            chain: HashChain::new(prior.last_hash),
            next_seq: prior.next_seq,
            last_checkpoint_ms: cur.last_checkpoint_ms.or(cur.first_time).unwrap_or(now_ms),
            since_checkpoint: cur.since_checkpoint,
            store,
            identity: None,
        };
        log.retention(now_ms)?;
        Ok(log)
    }

    /// The `seq` the next line takes.
    #[must_use]
    pub fn next_seq(&self) -> u64 {
        self.next_seq
    }

    fn write_line(&mut self, l: &Line) -> Result<(), PersistError> {
        let mut bytes =
            serde_json::to_vec(l).map_err(|_| PersistError::Invalid("access record"))?;
        let path = self.dir.join(LOG_NAME);
        let mut chain = self.chain.clone();
        chain.push(&bytes);
        bytes.push(b'\n');
        // The chain moves only once the line is written, so a failed write
        // leaves the next line linked to the last one on disk.
        self.file
            .write_all(&bytes)
            .and_then(|()| self.file.sync_data())
            .map_err(|e| io_err(&path, &e))?;
        self.chain = chain;
        self.size += bytes.len() as u64;
        if self.month.is_none() {
            self.month = Some(month_of(l.time_ms));
        }
        self.next_seq += 1;
        Ok(())
    }

    fn line(&self, time_ms: u64) -> Line {
        Line {
            seq: self.next_seq,
            time_ms,
            prev: hex(&self.chain.head()),
            access: None,
            checkpoint: None,
            gap: None,
        }
    }

    /// Rotates the current file when its month is over or it is too large.
    fn maybe_rotate(&mut self, now_ms: u64) -> Result<(), PersistError> {
        let Some(month) = self.month else {
            return Ok(());
        };
        if self.size == 0 || (month == month_of(now_ms) && self.size < ROTATE_BYTES) {
            return Ok(());
        }
        let (y, m) = if month.0 == i64::MIN {
            month_of(now_ms)
        } else {
            month
        };
        let base = format!("{LOG_NAME}.{y:04}-{m:02}");
        let mut name = base.clone();
        let mut n = 1;
        while std::fs::symlink_metadata(self.dir.join(&name)).is_ok() {
            if n > 9999 {
                return Err(PersistError::Invalid("too many rotated access logs"));
            }
            name = format!("{base}.{n}");
            n += 1;
        }
        let from = self.dir.join(LOG_NAME);
        let to = self.dir.join(&name);
        std::fs::rename(&from, &to).map_err(|e| io_err(&to, &e))?;
        self.file = open_private_append(&from)?;
        self.size = 0;
        self.month = None;
        Ok(())
    }

    /// Appends an access record (rotating first when due), then a
    /// checkpoint when one is due.
    pub fn append(&mut self, r: &AccessRecord, now_ms: u64) -> Result<(), PersistError> {
        self.maybe_rotate(now_ms)?;
        let mut l = self.line(r.time_ms);
        l.access = Some(r.into());
        self.write_line(&l)?;
        self.since_checkpoint += 1;
        if self.since_checkpoint >= CHECKPOINT_EVERY {
            self.checkpoint(now_ms, CheckpointReason::Count, None)?;
        } else if now_ms.saturating_sub(self.last_checkpoint_ms) >= CHECKPOINT_INTERVAL_MS {
            self.checkpoint(now_ms, CheckpointReason::Daily, None)?;
        }
        Ok(())
    }

    /// Records that `n` records were lost (the writer's queue was full).
    pub fn note_dropped(&mut self, n: u64, now_ms: u64) -> Result<(), PersistError> {
        self.maybe_rotate(now_ms)?;
        let mut l = self.line(now_ms);
        l.gap = Some(GapJson { dropped: n });
        self.write_line(&l)
    }

    /// Periodic work: the daily checkpoint (when records were added) and
    /// retention.
    pub fn tick(&mut self, now_ms: u64) -> Result<(), PersistError> {
        if self.since_checkpoint > 0
            && now_ms.saturating_sub(self.last_checkpoint_ms) >= CHECKPOINT_INTERVAL_MS
        {
            self.maybe_rotate(now_ms)?;
            self.checkpoint(now_ms, CheckpointReason::Daily, None)?;
        }
        self.retention(now_ms)
    }

    /// At daemon exit: records lost records, if any. (No checkpoint: a
    /// signature may need the keyring, which must not hold up an exit.)
    pub fn close(&mut self, now_ms: u64, dropped: u64) -> Result<(), PersistError> {
        if dropped > 0 {
            self.note_dropped(dropped, now_ms)?;
        }
        Ok(())
    }

    /// The daemon identity, loaded or created on this first need (spec
    /// 18.4). An error (no store, locked keyring) leaves the checkpoint
    /// unsigned with the reason; the next checkpoint tries again.
    fn identity(&mut self) -> Result<&Identity, String> {
        if self.identity.is_none() {
            let store = self.store.as_ref().ok_or("no key store")?;
            let id = Identity::load_or_create(&**store, identity_service(), IDENTITY_NAME)
                .map_err(|e| e.to_string())?;
            self.identity = Some(id);
        }
        self.identity.as_ref().ok_or_else(String::new)
    }

    /// Writes a checkpoint now.
    pub fn checkpoint(
        &mut self,
        now_ms: u64,
        reason: CheckpointReason,
        deleted: Option<DeletedRange>,
    ) -> Result<(), PersistError> {
        let mut l = self.line(now_ms);
        let msg = checkpoint_message(
            l.seq,
            l.time_ms,
            &self.chain.head(),
            reason,
            deleted.as_ref(),
        );
        let mut cp = CheckpointJson {
            reason,
            deleted,
            key_id: None,
            public: None,
            sig: None,
            unsigned: None,
        };
        match self.identity() {
            Ok(id) => match id.try_sign(&msg) {
                Ok(sig) => {
                    cp.key_id = Some(id.key_id().hex());
                    cp.public = Some(hex(&id.public().sec1()));
                    cp.sig = Some(hex(&sig));
                }
                Err(e) => cp.unsigned = Some(sanitize(&e.to_string(), DETAIL_MAX)),
            },
            Err(e) => cp.unsigned = Some(sanitize(&e, DETAIL_MAX)),
        }
        l.checkpoint = Some(cp);
        self.write_line(&l)?;
        self.since_checkpoint = 0;
        self.last_checkpoint_ms = now_ms;
        Ok(())
    }

    /// Deletes rotated files whose month ended more than
    /// [`RETENTION_DAYS`] ago (oldest first, so the deleted range is a
    /// prefix of the chain), after a checkpoint naming the range.
    pub fn retention(&mut self, now_ms: u64) -> Result<(), PersistError> {
        let cutoff = now_ms.saturating_sub(RETENTION_DAYS * DAY_MS);
        let old: Vec<String> = rotated_files(&self.dir)
            .into_iter()
            .take_while(|(_, (y, m, _))| next_month_start_ms(*y, *m) <= cutoff)
            .map(|(n, _)| n)
            .collect();
        if old.is_empty() {
            return Ok(());
        }
        let mut first_seq = None;
        let mut last = Tail::default();
        let mut files = Vec::new();
        for name in &old {
            let Ok(b) = read_private(&self.dir.join(name), LOG_FILE_MAX) else {
                // Not ours to delete (a link, foreign, unreadable): stop
                // here so the deleted range stays a prefix.
                break;
            };
            let t = tail_of(&b);
            if t.lines == 0 {
                files.push(name.clone());
                continue;
            }
            if first_seq.is_none() {
                first_seq = Some(t.first_seq.unwrap_or(0));
            }
            last = t;
            files.push(name.clone());
        }
        if files.is_empty() {
            return Ok(());
        }
        if let Some(first_seq) = first_seq {
            self.maybe_rotate(now_ms)?;
            let range = DeletedRange {
                files: files.clone(),
                first_seq,
                last_seq: last.next_seq.saturating_sub(1),
                last_hash: hex(&last.last_hash),
            };
            self.checkpoint(now_ms, CheckpointReason::Retention, Some(range))?;
        }
        for name in &files {
            let p = self.dir.join(name);
            std::fs::remove_file(&p).map_err(|e| io_err(&p, &e))?;
        }
        Ok(())
    }
}

// ------------------------------------------------------------------ verify

/// `--verify-log` (spec 16.5): checks every file of the log in `dir`
/// (`<state>/sessiond`) in order: each line within [`LINE_MAX`], a record
/// of exactly one kind, `seq` consecutive, `prev` equal to the hash of the
/// line before, every checkpoint signature (by `expected` when given, else
/// by the key the checkpoint names), and a start that is either the first
/// record ever (`seq` 0, `prev` zeros) or the record after a range a
/// retention checkpoint names. Reports the first bad record (its index
/// among the records checked, 0-based).
#[must_use]
pub fn verify_log(dir: &Path, expected: Option<&PublicKey>) -> LogVerdict {
    let mut files: Vec<String> = rotated_files(dir).into_iter().map(|(n, _)| n).collect();
    if std::fs::symlink_metadata(dir.join(LOG_NAME)).is_ok() {
        files.push(LOG_NAME.to_owned());
    }
    let mut v = LogVerdict {
        ok: true,
        records: 0,
        checkpoints: 0,
        signed_checkpoints: 0,
        first_bad: None,
        message: String::new(),
    };
    let mut chain = HashChain::default();
    let mut expect_seq: Option<u64> = None;
    let mut start: Option<([u8; 32], u64)> = None;
    let mut deleted: Vec<([u8; 32], u64)> = Vec::new();
    let mut keys: Vec<String> = Vec::new();

    let fail = |v: &mut LogVerdict, at: u64, msg: String| {
        v.ok = false;
        v.first_bad = Some(at);
        v.message = sanitize(&msg, MESSAGE_MAX);
    };

    'files: for name in &files {
        let b = match read_private(&dir.join(name), LOG_FILE_MAX) {
            Ok(b) => b,
            Err(e) => {
                let at = v.records;
                fail(&mut v, at, format!("{name}: {e}"));
                break;
            }
        };
        let (lines, torn) = split_lines(&b);
        let n = lines.len();
        for (i, raw) in lines.into_iter().enumerate() {
            let at = v.records;
            let where_ = format!("{name} line {}", i + 1);
            if torn && i + 1 == n {
                fail(&mut v, at, format!("{where_}: incomplete record"));
                break 'files;
            }
            if raw.len() > LINE_MAX {
                fail(&mut v, at, format!("{where_}: record too long"));
                break 'files;
            }
            let Ok(l) = serde_json::from_slice::<Line>(raw) else {
                fail(&mut v, at, format!("{where_}: not a record"));
                break 'files;
            };
            if l.kinds() != 1 {
                fail(&mut v, at, format!("{where_}: not a record"));
                break 'files;
            }
            let Some(prev) = unhex::<32>(&l.prev) else {
                fail(&mut v, at, format!("{where_}: bad link"));
                break 'files;
            };
            match expect_seq {
                None => {
                    start = Some((prev, l.seq));
                    chain = HashChain::new(prev);
                }
                Some(s) if s != l.seq => {
                    fail(
                        &mut v,
                        at,
                        format!("{where_}: sequence {} where {s} was expected", l.seq),
                    );
                    break 'files;
                }
                Some(_) => {}
            }
            if chain.follow(&prev, raw).is_err() {
                fail(&mut v, at, format!("{where_}: hash chain broken"));
                break 'files;
            }
            expect_seq = Some(l.seq.saturating_add(1));
            v.records += 1;
            if let Some(cp) = &l.checkpoint {
                v.checkpoints += 1;
                match check_checkpoint(&l, cp, &prev, expected) {
                    Ok(Some(key)) => {
                        v.signed_checkpoints += 1;
                        if !keys.contains(&key) {
                            keys.push(key);
                        }
                    }
                    Ok(None) => {}
                    Err(why) => {
                        fail(&mut v, at, format!("{where_}: {why}"));
                        break 'files;
                    }
                }
                if let Some(d) = &cp.deleted
                    && let Some(h) = unhex::<32>(&d.last_hash)
                {
                    deleted.push((h, d.last_seq.saturating_add(1)));
                }
            }
        }
    }
    if v.ok
        && let Some((prev, seq)) = start
        && !(prev == [0; 32] && seq == 0)
        && !deleted.contains(&(prev, seq))
    {
        fail(
            &mut v,
            0,
            "the log does not start at its first record and no retention checkpoint names the \
             deleted range"
                .into(),
        );
    }
    if v.ok {
        v.message = sanitize(
            &format!(
                "access log intact: {} records, {} checkpoints ({} signed{})",
                v.records,
                v.checkpoints,
                v.signed_checkpoints,
                match keys.len() {
                    0 => String::new(),
                    1 => format!(" by key {}", keys[0]),
                    k => format!(" by {k} keys"),
                }
            ),
            MESSAGE_MAX,
        );
    }
    v
}

/// Checks one checkpoint: `Ok(Some(key id))` signed and valid, `Ok(None)`
/// unsigned, `Err` otherwise.
fn check_checkpoint(
    l: &Line,
    cp: &CheckpointJson,
    prev: &[u8; 32],
    expected: Option<&PublicKey>,
) -> Result<Option<String>, &'static str> {
    if cp.deleted.is_some() != (cp.reason == CheckpointReason::Retention) {
        return Err("retention checkpoint without a range, or a range elsewhere");
    }
    if let Some(d) = &cp.deleted
        && (unhex::<32>(&d.last_hash).is_none() || d.first_seq > d.last_seq)
    {
        return Err("bad deleted range");
    }
    match (&cp.sig, &cp.public, &cp.key_id) {
        (None, None, None) => {
            if cp.unsigned.is_none() {
                return Err("checkpoint neither signed nor marked unsigned");
            }
            Ok(None)
        }
        (Some(sig), Some(public), Some(key_id)) => {
            if cp.unsigned.is_some() {
                return Err("checkpoint both signed and unsigned");
            }
            let point = unhex::<65>(public).ok_or("bad checkpoint key")?;
            let key = PublicKey::from_sec1(&point).map_err(|_| "bad checkpoint key")?;
            if key.key_id().hex() != *key_id {
                return Err("checkpoint key id does not match its key");
            }
            if expected.is_some_and(|e| *e != key) {
                return Err("checkpoint signed by another key than the daemon's");
            }
            let sig = unhex::<SIGNATURE_LEN>(sig).ok_or("bad checkpoint signature")?;
            let msg = checkpoint_message(l.seq, l.time_ms, prev, cp.reason, cp.deleted.as_ref());
            if !crabitty_crypto::verify(&key, &msg, &sig) {
                return Err("checkpoint signature does not verify");
            }
            Ok(Some(key_id.clone()))
        }
        _ => Err("checkpoint with a partial signature"),
    }
}

/// [`verify_log`] with the daemon identity read (never created) from
/// `store`: checkpoints must be signed by it. Without a stored identity
/// any valid signature is accepted and the message says so.
#[must_use]
pub fn verify_log_with_store(dir: &Path, store: &dyn KeyStore) -> LogVerdict {
    let key = match store.get(identity_service(), IDENTITY_NAME) {
        Ok(Some(der)) => {
            let der = crabitty_crypto::zeroize::Zeroizing::new(der);
            Identity::from_pkcs8(&der).ok().map(|i| i.public())
        }
        _ => None,
    };
    let mut v = verify_log(dir, key.as_ref());
    if key.is_none() {
        v.message = sanitize(
            &format!(
                "{} (no daemon identity to compare signatures with)",
                v.message
            ),
            MESSAGE_MAX,
        );
    }
    v
}

/// `sessiond --verify-log` with no daemon running, from the client: the
/// log under `state_dir` (the daemon's state directory, `AppDirs::state`)
/// checked as [`verify_log_with_store`] does, with the identity read
/// (never created) from the store the daemon opens there. Reads only:
/// nothing is started, created or written. The message says that the log
/// was read without the daemon.
#[must_use]
pub fn verify_log_offline(state_dir: &Path) -> LogVerdict {
    // The store `actor::open_key_store` opens, without its lines on
    // standard error: the secret helper beside this executable, none as
    // root.
    let tool = std::env::current_exe()
        .ok()
        .and_then(|e| Some(e.parent()?.join(crabitty_brand::PLUGIN_TOOL_BINARY_NAME)))
        .filter(|p| p.is_file() && !crate::root::is_root());
    let store = crabitty_crypto::KeychainStore::new(crabitty_keychain::headless_chain(
        state_dir,
        tool.as_deref(),
    ));
    verify_offline_with_store(state_dir, &store)
}

/// [`verify_log_offline`] with `store` in place of the daemon's.
#[must_use]
pub fn verify_offline_with_store(state_dir: &Path, store: &dyn KeyStore) -> LogVerdict {
    let mut v = verify_log_with_store(&state_dir.join(SESSIOND_DIR), store);
    let note = "read from the log's files, because the session daemon is not running";
    let found = v.message.trim();
    v.message = if found.is_empty() {
        note.to_owned()
    } else {
        sanitize(&format!("{found}; {note}"), MESSAGE_MAX)
    };
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_crypto::MemoryKeyStore;
    use crabitty_session_proto::ids::SessionId;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let mut r = [0u8; 8];
            getrandom::getrandom(&mut r).unwrap();
            let p = std::env::temp_dir()
                .join(format!("sessiond-log-test-{:016x}", u64::from_le_bytes(r)));
            ensure_private_dir(&p).unwrap();
            Self(p)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// 2025-11-17T00:00:00Z.
    const T0: u64 = 1_763_337_600_000;

    fn rec(i: u64, action: AccessAction) -> AccessRecord {
        AccessRecord {
            time_ms: T0 + i,
            action,
            session: Some(SessionId(i % 3)),
            client_kind: Some(ClientKind::Tui),
            role: Some(Role::ReadWrite),
            transport: if i.is_multiple_of(2) {
                PeerKind::Local
            } else {
                PeerKind::Ssh
            },
            pid: Some(4000 + i as u32),
            uid: Some(1000),
            bridge_addr: (i % 2 == 1).then(|| "192.0.2.7 51000 198.51.100.2 22".into()),
            detail: None,
            control: None,
        }
    }

    fn store() -> Arc<dyn KeyStore> {
        Arc::new(MemoryKeyStore::default())
    }

    /// Every file of `dir` with its bytes, sorted by name (none when the
    /// folder does not exist).
    fn contents(dir: &Path) -> Vec<(String, Vec<u8>)> {
        let mut v: Vec<(String, Vec<u8>)> = std::fs::read_dir(dir)
            .map(|r| {
                r.filter_map(Result::ok)
                    .map(|e| {
                        let b = std::fs::read(e.path()).unwrap_or_default();
                        (e.file_name().to_string_lossy().into_owned(), b)
                    })
                    .collect()
            })
            .unwrap_or_default();
        v.sort();
        v
    }

    /// Broken, `sessiond --verify-log` with no daemon running would create
    /// the state folder, write to the log or make a daemon identity, or
    /// would give another verdict than the daemon gives for the same files,
    /// or would not say that the daemon was not asked.
    #[test]
    fn the_log_is_verified_without_a_daemon_and_nothing_is_written() {
        let d = TempDir::new();
        let ks = store();
        // No state folder at all: an empty, sound log, and still no folder.
        let absent = d.0.join("never");
        let v = verify_offline_with_store(&absent, &*ks);
        assert!(v.ok, "{}", v.message);
        assert_eq!(v.records, 0);
        assert!(
            v.message.contains("the session daemon is not running"),
            "{}",
            v.message
        );
        assert!(
            std::fs::symlink_metadata(&absent).is_err(),
            "nothing was created"
        );
        assert!(
            ks.get(identity_service(), IDENTITY_NAME).unwrap().is_none(),
            "no identity was made"
        );

        // A log the daemon wrote, with a signed checkpoint.
        let dir = d.0.join(SESSIOND_DIR);
        let mut log = AccessLog::open(&dir, Some(Arc::clone(&ks)), T0).unwrap();
        for i in 0..CHECKPOINT_EVERY {
            log.append(&rec(i, AccessAction::Attach), T0 + i).unwrap();
        }
        drop(log);
        let before = contents(&dir);
        let daemon = verify_log_with_store(&dir, &*ks);
        let v = verify_offline_with_store(&d.0, &*ks);
        assert!(v.ok, "{}", v.message);
        assert_eq!(
            (v.records, v.checkpoints, v.signed_checkpoints, v.first_bad),
            (
                daemon.records,
                daemon.checkpoints,
                daemon.signed_checkpoints,
                daemon.first_bad
            )
        );
        assert_eq!(v.signed_checkpoints, 1);
        assert!(
            v.message.contains("the session daemon is not running"),
            "{}",
            v.message
        );
        assert_eq!(contents(&dir), before, "the log was not written to");

        // A broken log is reported broken, at the same record.
        let mut l = lines(&dir);
        l[3] = l[3].replace("\"uid\":1000", "\"uid\":1001");
        rewrite(&dir, &l);
        let daemon = verify_log_with_store(&dir, &*ks);
        let v = verify_offline_with_store(&d.0, &*ks);
        assert!(!v.ok);
        assert_eq!(v.first_bad, daemon.first_bad);
        assert!(v.first_bad.is_some());
    }

    fn lines(dir: &Path) -> Vec<String> {
        std::fs::read_to_string(dir.join(LOG_NAME))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn rewrite(dir: &Path, lines: &[String]) {
        let mut s = lines.join("\n");
        s.push('\n');
        std::fs::write(dir.join(LOG_NAME), s).unwrap();
    }

    #[test]
    fn a_peer_of_another_account_and_a_rename_are_written_by_name() {
        let d = TempDir::new();
        let mut log = AccessLog::open(&d.0, None, T0).unwrap();
        let mut attach = rec(0, AccessAction::Attach);
        attach.transport = PeerKind::Shared;
        log.append(&attach, T0).unwrap();
        log.append(&rec(1, AccessAction::Rename), T0 + 1).unwrap();
        let v = verify_log(&d.0, None);
        assert!(v.ok, "{}", v.message);
        let l = lines(&d.0);
        assert!(l[0].contains("\"transport\":\"shared\""), "{}", l[0]);
        assert!(l[1].contains("\"action\":\"rename\""), "{}", l[1]);
    }

    /// Broken, this shows a move between sessions written under another
    /// action's name, or a log with one that no longer verifies.
    #[test]
    fn a_move_is_written_as_moved_and_verifies() {
        let d = TempDir::new();
        let mut log = AccessLog::open(&d.0, None, T0).unwrap();
        let mut moved = rec(0, AccessAction::Moved);
        moved.detail = Some("tab @12 from work".into());
        log.append(&moved, T0).unwrap();
        let v = verify_log(&d.0, None);
        assert!(v.ok, "{}", v.message);
        let l = lines(&d.0);
        assert!(l[0].contains("\"action\":\"moved\""), "{}", l[0]);
        assert!(l[0].contains("tab @12 from work"), "{}", l[0]);
    }

    #[test]
    fn sharing_records_are_written_and_verify() {
        let d = TempDir::new();
        let mut log = AccessLog::open(&d.0, None, T0).unwrap();
        // A log that a daemon without these values wrote first.
        log.append(&rec(0, AccessAction::Attach), T0).unwrap();
        let shared = |i: u64, action, uid: Option<u32>, detail: &str| {
            let mut r = rec(i, action);
            r.transport = PeerKind::Shared;
            r.uid = uid;
            r.pid = None;
            r.bridge_addr = None;
            r.detail = Some(detail.into());
            r
        };
        let records = [
            shared(
                1,
                AccessAction::ShareAllow,
                Some(1001),
                "at start: dana read-write sessions build,deploy",
            ),
            shared(
                2,
                AccessAction::ShareSocket,
                None,
                "listening /tmp/x-1000/s",
            ),
            shared(3, AccessAction::Attach, Some(1001), "dana"),
            shared(
                4,
                AccessAction::Refused,
                Some(1001),
                "dana: asked for a session outside its scope",
            ),
            shared(
                5,
                AccessAction::Detach,
                Some(1001),
                "dana: removed\nfrom the list",
            ),
            shared(
                6,
                AccessAction::ShareDeny,
                Some(1001),
                "dana removed from the list; closed 1",
            ),
            shared(
                7,
                AccessAction::ShareRefused,
                None,
                "40 connections; uids 1002 x38, 1003 x2",
            ),
            shared(8, AccessAction::ShareSocket, None, "removed"),
        ];
        for (i, r) in records.iter().enumerate() {
            log.append(r, T0 + 1 + i as u64).unwrap();
        }
        let v = verify_log(&d.0, None);
        assert!(v.ok, "{}", v.message);
        assert_eq!((v.records, v.first_bad), (9, None));
        let l = lines(&d.0);
        for (line, action) in l[1..].iter().zip([
            "share_allow",
            "share_socket",
            "attach",
            "refused",
            "detach",
            "share_deny",
            "share_refused",
            "share_socket",
        ]) {
            assert!(line.contains(&format!("\"action\":\"{action}\"")), "{line}");
            assert!(line.contains("\"transport\":\"shared\""), "{line}");
        }
        assert!(l[1].contains("\"uid\":1001"), "{}", l[1]);
        assert!(l[2].contains("\"uid\":null"), "{}", l[2]);
        // A line break in a name cannot start a line of its own.
        assert!(
            l[5].contains("\"detail\":\"dana: removedfrom the list\""),
            "{}",
            l[5]
        );
        assert_eq!(l.len(), 9);
        // Reopened, the chain goes on over the new values.
        drop(log);
        let mut log = AccessLog::open(&d.0, None, T0 + 100).unwrap();
        log.append(&records[0], T0 + 100).unwrap();
        assert!(verify_log(&d.0, None).ok);
    }

    #[test]
    fn a_command_a_program_ran_is_written_and_verifies() {
        use crate::msg::ControlAccess;
        let d = TempDir::new();
        let mut log = AccessLog::open(&d.0, None, T0).unwrap();
        let mut r = rec(0, AccessAction::ControlRun);
        r.role = None;
        r.control = Some(Box::new(ControlAccess {
            control: 78,
            pane: Some(5),
            bytes: Some(6),
            sha256: Some("cd".repeat(32)),
            ..ControlAccess::default()
        }));
        log.append(&r, T0).unwrap();
        let v = verify_log(&d.0, None);
        assert!(v.ok, "{}", v.message);
        let l = lines(&d.0);
        assert!(l[0].contains("\"action\":\"control_run\""), "{}", l[0]);
        assert!(l[0].contains("\"control\":78"), "{}", l[0]);
        assert!(l[0].contains("\"bytes\":6"), "{}", l[0]);
        assert!(!l[0].contains("\"text\""), "{}", l[0]);
        // Nothing says how the write came to be allowed: nobody is asked.
        assert!(!l[0].contains("approv"), "{}", l[0]);
    }

    #[test]
    fn what_happened_to_tokens_is_written_and_verifies() {
        use crate::msg::ControlAccess;
        let d = TempDir::new();
        let mut log = AccessLog::open(&d.0, None, T0).unwrap();
        let token = |i: u64, action, detail: Option<&str>| {
            let mut r = rec(i, action);
            r.session = None;
            r.role = None;
            r.detail = detail.map(str::to_owned);
            r.control = Some(Box::new(ControlAccess {
                token: Some("build-bot".into()),
                rights: Some("read_screen,write".into()),
                ..ControlAccess::default()
            }));
            r
        };
        let records = [
            token(0, AccessAction::TokenMint, None),
            token(1, AccessAction::TokenMint, Some("cancelled")),
            token(2, AccessAction::TokenRevoke, None),
            token(
                3,
                AccessAction::TokenExpired,
                Some("2 control attachments closed"),
            ),
        ];
        for (i, r) in records.iter().enumerate() {
            log.append(r, T0 + i as u64).unwrap();
        }
        let v = verify_log(&d.0, None);
        assert!(v.ok, "{}", v.message);
        assert_eq!((v.records, v.first_bad), (4, None));
        let l = lines(&d.0);
        for (line, action) in
            l.iter()
                .zip(["token_mint", "token_mint", "token_revoke", "token_expired"])
        {
            assert!(line.contains(&format!("\"action\":\"{action}\"")), "{line}");
            assert!(line.contains("\"token\":\"build-bot\""), "{line}");
            assert!(line.contains("\"rights\":\"read_screen,write\""), "{line}");
            // A record about a token names no control attachment.
            assert!(!line.contains("\"control\""), "{line}");
        }
        assert!(!l[0].contains("approv"), "{}", l[0]);
        assert!(l[1].contains("\"detail\":\"cancelled\""), "{}", l[1]);
        assert!(
            l[3].contains("\"detail\":\"2 control attachments closed\""),
            "{}",
            l[3]
        );
    }

    #[test]
    fn what_a_plugin_read_and_wrote_is_written_and_verifies() {
        use crate::msg::ControlAccess;
        let d = TempDir::new();
        let mut log = AccessLog::open(&d.0, None, T0).unwrap();
        let with = |i: u64, action, detail: Option<&str>, c: ControlAccess| {
            let mut r = rec(i, action);
            r.role = None;
            r.client_kind = None;
            r.detail = detail.map(str::to_owned);
            r.control = Some(Box::new(ControlAccess {
                plugin: Some("io.example.agents".into()),
                pane: Some(5),
                ..c
            }));
            r
        };
        let records = [
            with(
                0,
                AccessAction::PluginRead,
                None,
                ControlAccess {
                    rows: Some(40),
                    bytes: Some(900),
                    calls: Some(1),
                    sha256: Some("ab".repeat(32)),
                    ..ControlAccess::default()
                },
            ),
            with(
                1,
                AccessAction::PluginRead,
                None,
                ControlAccess {
                    rows: Some(80),
                    bytes: Some(1800),
                    calls: Some(2),
                    ..ControlAccess::default()
                },
            ),
            with(
                2,
                AccessAction::PluginWrite,
                None,
                ControlAccess {
                    bytes: Some(4),
                    sha256: Some("cd".repeat(32)),
                    ..ControlAccess::default()
                },
            ),
            with(
                3,
                AccessAction::ControlRefused,
                Some("pane_exited"),
                ControlAccess {
                    bytes: Some(26),
                    sha256: Some("ef".repeat(32)),
                    ..ControlAccess::default()
                },
            ),
        ];
        for (i, r) in records.iter().enumerate() {
            log.append(r, T0 + i as u64).unwrap();
        }
        let v = verify_log(&d.0, None);
        assert!(v.ok, "{}", v.message);
        assert_eq!((v.records, v.first_bad), (4, None));
        let l = lines(&d.0);
        for line in &l {
            assert!(line.contains("\"plugin\":\"io.example.agents\""), "{line}");
            assert!(!line.contains("approv"), "{line}");
            // A record about a plugin names no control attachment.
            assert!(!line.contains("\"control\""), "{line}");
        }
        assert!(l[0].contains("\"action\":\"plugin_read\""), "{}", l[0]);
        assert!(l[0].contains("\"calls\":1"), "{}", l[0]);
        assert!(l[1].contains("\"calls\":2"), "{}", l[1]);
        assert!(!l[1].contains("sha256"), "{}", l[1]);
        assert!(l[2].contains("\"action\":\"plugin_write\""), "{}", l[2]);
        assert!(l[3].contains("\"detail\":\"pane_exited\""), "{}", l[3]);
        // Every other record leaves the field out.
        log.append(&rec(4, AccessAction::Attach), T0 + 4).unwrap();
        assert!(!lines(&d.0)[4].contains("plugin"));
    }

    #[test]
    fn what_a_program_did_to_a_session_is_written_and_verifies() {
        use crate::msg::ControlAccess;
        let d = TempDir::new();
        let mut log = AccessLog::open(&d.0, None, T0).unwrap();
        let hash = "ab".repeat(32);
        let with = |i: u64, action, detail: Option<&str>, c: ControlAccess| {
            let mut r = rec(i, action);
            r.role = None;
            r.detail = detail.map(str::to_owned);
            r.control = Some(Box::new(ControlAccess { control: 77, ..c }));
            r
        };
        let records = [
            with(
                0,
                AccessAction::ControlOpen,
                None,
                ControlAccess {
                    rights: Some("read_screen,read_history,write".into()),
                    token: Some("build\u{1b}[2Jbot".into()),
                    ..ControlAccess::default()
                },
            ),
            with(
                1,
                AccessAction::ControlCapture,
                None,
                ControlAccess {
                    pane: Some(5),
                    rows: Some(24),
                    bytes: Some(900),
                    calls: Some(1),
                    sha256: Some(hash.clone()),
                    ..ControlAccess::default()
                },
            ),
            with(
                2,
                AccessAction::ControlSend,
                None,
                ControlAccess {
                    pane: Some(5),
                    bytes: Some(9),
                    sha256: Some(hash.clone()),
                    text: Some("make\rx\u{9b}2J\u{202e}".into()),
                    text_cut: Some(true),
                    ..ControlAccess::default()
                },
            ),
            with(
                3,
                AccessAction::ControlRefused,
                Some("line_not_empty"),
                ControlAccess {
                    pane: Some(5),
                    bytes: Some(4),
                    sha256: Some(hash.clone()),
                    ..ControlAccess::default()
                },
            ),
            with(4, AccessAction::ControlKick, None, ControlAccess::default()),
            with(
                5,
                AccessAction::ControlClose,
                None,
                ControlAccess::default(),
            ),
        ];
        for (i, r) in records.iter().enumerate() {
            log.append(r, T0 + i as u64).unwrap();
        }
        // A record of anything else carries none of these fields.
        log.append(&rec(6, AccessAction::Attach), T0 + 6).unwrap();
        let v = verify_log(&d.0, None);
        assert!(v.ok, "{}", v.message);
        assert_eq!((v.records, v.first_bad), (7, None));

        let l = lines(&d.0);
        for (line, action) in l.iter().zip([
            "control_open",
            "control_capture",
            "control_send",
            "control_refused",
            "control_kick",
            "control_close",
        ]) {
            assert!(line.contains(&format!("\"action\":\"{action}\"")), "{line}");
            assert!(line.contains("\"control\":77"), "{line}");
            // A control attachment has no role of its own.
            assert!(line.contains("\"role\":null"), "{line}");
        }
        assert!(
            l[0].contains("\"rights\":\"read_screen,read_history,write\""),
            "{}",
            l[0]
        );
        assert!(l[0].contains("\"token\":\"build[2Jbot\""), "{}", l[0]);
        assert!(l[1].contains("\"rows\":24"), "{}", l[1]);
        assert!(l[1].contains("\"calls\":1"), "{}", l[1]);
        assert!(l[1].contains(&format!("\"sha256\":\"{hash}\"")), "{}", l[1]);
        assert!(!l[1].contains("\"text\""), "{}", l[1]);
        assert!(l[2].contains("\"pane\":5"), "{}", l[2]);
        assert!(l[2].contains("\"bytes\":9"), "{}", l[2]);
        assert!(!l[2].contains("approv"), "{}", l[2]);
        // The Enter is escaped by JSON; what could change the terminal of
        // somebody who prints the log is replaced.
        assert!(
            l[2].contains("\"text\":\"make\\rx\u{fffd}2J\u{fffd}\""),
            "{}",
            l[2]
        );
        assert!(l[2].contains("\"text_cut\":true"), "{}", l[2]);
        assert!(l[3].contains("\"detail\":\"line_not_empty\""), "{}", l[3]);
        assert!(!l[6].contains("\"control\""), "{}", l[6]);
        assert!(!l[6].contains("\"sha256\""), "{}", l[6]);

        // A changed hash of what was typed breaks the chain.
        let mut changed = l.clone();
        changed[2] = changed[2].replace(&hash, &"cd".repeat(32));
        rewrite(&d.0, &changed);
        assert!(!verify_log(&d.0, None).ok);
    }

    #[test]
    fn records_chain_and_verify() {
        let d = TempDir::new();
        let mut log = AccessLog::open(&d.0, None, T0).unwrap();
        for i in 0..5 {
            log.append(&rec(i, AccessAction::Attach), T0 + i).unwrap();
        }
        let mut refused = rec(5, AccessAction::Refused);
        refused.detail = Some("peer uid 0\u{1b}[2J".into());
        log.append(&refused, T0 + 5).unwrap();
        let v = verify_log(&d.0, None);
        assert!(v.ok, "{}", v.message);
        assert_eq!((v.records, v.checkpoints, v.first_bad), (6, 0, None));

        let l = lines(&d.0);
        assert!(l[0].contains(&format!("\"prev\":\"{}\"", "0".repeat(64))));
        assert!(l[1].contains("\"action\":\"attach\""));
        assert!(l[1].contains("\"transport\":\"ssh\""));
        assert!(l[1].contains("\"client_kind\":\"tui\""));
        assert!(l[1].contains("\"role\":\"read_write\""));
        assert!(l[5].contains("\"detail\":\"peer uid 0[2J\""), "{}", l[5]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            let m = std::fs::metadata(d.0.join(LOG_NAME)).unwrap();
            assert_eq!(m.mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn reopening_continues_the_chain() {
        let d = TempDir::new();
        let mut log = AccessLog::open(&d.0, None, T0).unwrap();
        log.append(&rec(0, AccessAction::New), T0).unwrap();
        drop(log);
        let mut log = AccessLog::open(&d.0, None, T0 + 10).unwrap();
        assert_eq!(log.next_seq(), 1);
        log.append(&rec(1, AccessAction::Detach), T0 + 10).unwrap();
        let v = verify_log(&d.0, None);
        assert!(v.ok, "{}", v.message);
        assert_eq!(v.records, 2);
    }

    #[test]
    fn tampering_is_reported_at_the_first_bad_record() {
        let d = TempDir::new();
        let mut log = AccessLog::open(&d.0, None, T0).unwrap();
        for i in 0..6 {
            log.append(&rec(i, AccessAction::Attach), T0 + i).unwrap();
        }
        drop(log);
        let orig = lines(&d.0);

        // A changed field.
        let mut l = orig.clone();
        l[3] = l[3].replace("\"uid\":1000", "\"uid\":1001");
        rewrite(&d.0, &l);
        let v = verify_log(&d.0, None);
        assert!(!v.ok);
        assert_eq!(
            v.first_bad,
            Some(4),
            "the next record's link breaks: {}",
            v.message
        );

        // A dropped record.
        let mut l = orig.clone();
        l.remove(2);
        rewrite(&d.0, &l);
        assert_eq!(verify_log(&d.0, None).first_bad, Some(2));

        // Reordered records.
        let mut l = orig.clone();
        l.swap(1, 2);
        rewrite(&d.0, &l);
        assert_eq!(verify_log(&d.0, None).first_bad, Some(1));

        // The first record removed: the log no longer starts at seq 0.
        let l = orig[1..].to_vec();
        rewrite(&d.0, &l);
        let v = verify_log(&d.0, None);
        assert_eq!(v.first_bad, Some(0), "{}", v.message);

        // Garbage and an extra field.
        let mut l = orig.clone();
        l[2] = "{not json".into();
        rewrite(&d.0, &l);
        assert_eq!(verify_log(&d.0, None).first_bad, Some(2));
        let mut l = orig.clone();
        l[2] = l[2].replacen('{', "{\"extra\":1,", 1);
        rewrite(&d.0, &l);
        assert_eq!(verify_log(&d.0, None).first_bad, Some(2));

        // Untouched again.
        rewrite(&d.0, &orig);
        assert!(verify_log(&d.0, None).ok);
    }

    #[test]
    fn a_torn_last_line_is_terminated_and_reported() {
        let d = TempDir::new();
        let mut log = AccessLog::open(&d.0, None, T0).unwrap();
        for i in 0..3 {
            log.append(&rec(i, AccessAction::Attach), T0 + i).unwrap();
        }
        drop(log);
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(d.0.join(LOG_NAME))
            .unwrap();
        f.write_all(b"{\"seq\":3,\"time").unwrap();
        drop(f);
        let v = verify_log(&d.0, None);
        assert_eq!(v.first_bad, Some(3), "{}", v.message);
        let mut log = AccessLog::open(&d.0, None, T0 + 10).unwrap();
        assert_eq!(log.next_seq(), 4);
        log.append(&rec(10, AccessAction::Attach), T0 + 10).unwrap();
        let l = lines(&d.0);
        assert_eq!(l.len(), 5);
        let v = verify_log(&d.0, None);
        assert_eq!(v.first_bad, Some(3), "{}", v.message);
    }

    #[test]
    fn checkpoints_every_thousand_records_are_signed() {
        let d = TempDir::new();
        let ks = store();
        let mut log = AccessLog::open(&d.0, Some(Arc::clone(&ks)), T0).unwrap();
        assert!(
            ks.get(identity_service(), IDENTITY_NAME).unwrap().is_none(),
            "no key before the first checkpoint (spec 18.4)"
        );
        for i in 0..CHECKPOINT_EVERY {
            log.append(&rec(i, AccessAction::Attach), T0 + i).unwrap();
        }
        let der = ks.get(identity_service(), IDENTITY_NAME).unwrap().unwrap();
        let key = Identity::from_pkcs8(&der).unwrap().public();
        let v = verify_log(&d.0, Some(&key));
        assert!(v.ok, "{}", v.message);
        assert_eq!(
            (v.records, v.checkpoints, v.signed_checkpoints),
            (CHECKPOINT_EVERY + 1, 1, 1)
        );
        let v = verify_log_with_store(&d.0, &*ks);
        assert!(v.ok, "{}", v.message);

        // Another daemon key is refused when the daemon's is known.
        let other = Identity::generate().unwrap().public();
        let v = verify_log(&d.0, Some(&other));
        assert!(!v.ok);
        assert_eq!(v.first_bad, Some(CHECKPOINT_EVERY));

        // A forged signature.
        let mut l = lines(&d.0);
        let last = l.len() - 1;
        let sig_at = l[last].find("\"sig\":\"").unwrap() + 7;
        let flipped = if &l[last][sig_at..=sig_at] == "0" {
            "1"
        } else {
            "0"
        };
        l[last].replace_range(sig_at..=sig_at, flipped);
        rewrite(&d.0, &l);
        let v = verify_log(&d.0, None);
        assert_eq!(v.first_bad, Some(CHECKPOINT_EVERY), "{}", v.message);
    }

    #[test]
    fn daily_checkpoints_are_unsigned_without_an_identity() {
        let d = TempDir::new();
        let mut log = AccessLog::open(&d.0, None, T0).unwrap();
        log.append(&rec(0, AccessAction::Attach), T0).unwrap();
        log.tick(T0 + DAY_MS / 2).unwrap();
        assert_eq!(log.next_seq(), 1, "no checkpoint before a day");
        log.tick(T0 + DAY_MS).unwrap();
        assert_eq!(log.next_seq(), 2);
        log.tick(T0 + 3 * DAY_MS).unwrap();
        assert_eq!(log.next_seq(), 2, "nothing new to checkpoint");
        let mut late = rec(1, AccessAction::Detach);
        late.time_ms = T0 + 3 * DAY_MS;
        log.append(&late, T0 + 3 * DAY_MS).unwrap();
        assert_eq!(
            log.next_seq(),
            4,
            "a record a day later brings a checkpoint"
        );
        let v = verify_log(&d.0, None);
        assert!(v.ok, "{}", v.message);
        assert_eq!((v.checkpoints, v.signed_checkpoints), (2, 0));
        assert!(lines(&d.0)[1].contains("\"unsigned\":\"no key store\""));
    }

    #[test]
    fn dropped_records_leave_a_gap_record() {
        let d = TempDir::new();
        let mut log = AccessLog::open(&d.0, None, T0).unwrap();
        log.append(&rec(0, AccessAction::Attach), T0).unwrap();
        log.note_dropped(17, T0 + 1).unwrap();
        log.close(T0 + 2, 3).unwrap();
        let l = lines(&d.0);
        assert!(l[1].contains("\"gap\":{\"dropped\":17}"));
        assert!(l[2].contains("\"gap\":{\"dropped\":3}"));
        assert!(verify_log(&d.0, None).ok);
    }

    #[test]
    fn monthly_rotation_and_retention_keep_the_log_verifiable() {
        let d = TempDir::new();
        let ks = store();
        let mut log = AccessLog::open(&d.0, Some(Arc::clone(&ks)), T0).unwrap();
        // November, December, January.
        let months = [T0, T0 + 20 * DAY_MS, T0 + 50 * DAY_MS];
        for (m, t) in months.iter().enumerate() {
            for i in 0..3 {
                let mut r = rec(i, AccessAction::Attach);
                r.time_ms = t + i;
                log.append(&r, t + i).unwrap();
            }
            assert_eq!(rotated_files(&d.0).len(), m);
        }
        let names: Vec<String> = rotated_files(&d.0).into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, vec!["access.log.2025-11", "access.log.2025-12"]);
        let v = verify_log(&d.0, None);
        assert!(v.ok, "{}", v.message);
        // Nine records and the daily checkpoints of December and January.
        assert_eq!((v.records, v.checkpoints, v.signed_checkpoints), (11, 2, 2));

        // November ended 2025-12-01; 90 days later it goes, with a signed
        // retention checkpoint naming the range. (The first tick also writes
        // the daily checkpoint, which rotates January's file.)
        let dec1 = next_month_start_ms(2025, 11);
        log.tick(dec1 + RETENTION_DAYS * DAY_MS - 1).unwrap();
        let names: Vec<String> = rotated_files(&d.0).into_iter().map(|(n, _)| n).collect();
        assert_eq!(
            names,
            vec![
                "access.log.2025-11",
                "access.log.2025-12",
                "access.log.2026-01"
            ]
        );
        log.tick(dec1 + RETENTION_DAYS * DAY_MS).unwrap();
        let names: Vec<String> = rotated_files(&d.0).into_iter().map(|(n, _)| n).collect();
        // (The retention checkpoint goes into March's file, so February's
        // is rotated first.)
        assert_eq!(
            names,
            vec![
                "access.log.2025-12",
                "access.log.2026-01",
                "access.log.2026-02"
            ]
        );
        let cur = lines(&d.0);
        let ret = cur.last().unwrap();
        assert!(ret.contains("\"reason\":\"retention\""), "{ret}");
        assert!(ret.contains("\"files\":[\"access.log.2025-11\"]"), "{ret}");
        assert!(ret.contains("\"first_seq\":0,\"last_seq\":2"), "{ret}");
        let v = verify_log_with_store(&d.0, &*ks);
        assert!(v.ok, "{}", v.message);
        assert!(v.checkpoints >= 2);
        assert_eq!(v.checkpoints, v.signed_checkpoints);

        // Deleting a file without a retention checkpoint is detected.
        std::fs::remove_file(d.0.join("access.log.2025-12")).unwrap();
        let v = verify_log(&d.0, None);
        assert!(!v.ok);
    }

    #[test]
    fn a_new_log_continues_after_retention_removed_everything() {
        let d = TempDir::new();
        let mut log = AccessLog::open(&d.0, None, T0).unwrap();
        log.append(&rec(0, AccessAction::Attach), T0).unwrap();
        drop(log);
        // A year later the daemon starts again: November is rotated at the
        // next write and deleted by retention after that.
        let later = T0 + 365 * DAY_MS;
        let mut log = AccessLog::open(&d.0, None, later).unwrap();
        let mut r = rec(1, AccessAction::Attach);
        r.time_ms = later;
        log.append(&r, later).unwrap();
        log.tick(later).unwrap();
        assert!(rotated_files(&d.0).is_empty());
        let v = verify_log(&d.0, None);
        assert!(v.ok, "{}", v.message);
    }

    #[cfg(unix)]
    #[test]
    fn unsafe_log_files_are_refused() {
        use std::os::unix::fs::PermissionsExt as _;
        let d = TempDir::new();
        let outside = d.0.join("outside");
        std::fs::write(&outside, b"").unwrap();
        std::os::unix::fs::symlink(&outside, d.0.join(LOG_NAME)).unwrap();
        assert!(AccessLog::open(&d.0, None, T0).is_err());
        assert!(!verify_log(&d.0, None).ok);
        std::fs::remove_file(d.0.join(LOG_NAME)).unwrap();

        std::fs::write(d.0.join(LOG_NAME), b"").unwrap();
        std::fs::set_permissions(d.0.join(LOG_NAME), std::fs::Permissions::from_mode(0o644))
            .unwrap();
        assert!(matches!(
            AccessLog::open(&d.0, None, T0),
            Err(PersistError::Unsafe { .. })
        ));
    }

    #[test]
    fn calendar_helpers() {
        assert_eq!(civil_from_days(0), (1970, 1));
        assert_eq!(month_of(T0), (2025, 11));
        assert_eq!(month_of(T0 + 14 * DAY_MS), (2025, 12));
        assert_eq!(next_month_start_ms(2025, 12), 1_767_225_600_000);
        assert_eq!(next_month_start_ms(2024, 2), 1_709_251_200_000);
        for days in [-1, 0, 59, 60, 365, 10_957, 20_000, 50_000] {
            let (y, m) = civil_from_days(days);
            assert!(days_from_civil(y, m) <= days && days - days_from_civil(y, m) < 31);
        }
        assert_eq!(rotated_key("access.log.2026-11"), Some((2026, 11, 0)));
        assert_eq!(rotated_key("access.log.2026-11.3"), Some((2026, 11, 3)));
        assert_eq!(rotated_key("access.log.2026-13"), None);
        assert_eq!(rotated_key("access.log.2026-11.03"), None);
        assert_eq!(rotated_key("access.log"), None);
        assert_eq!(rotated_key("access.log.x"), None);
    }

    #[test]
    fn checkpoint_message_binds_every_field() {
        let base = checkpoint_message(5, 6, &[1; 32], CheckpointReason::Count, None);
        assert!(base.starts_with(checkpoint_context().as_bytes()));
        assert_ne!(
            base,
            checkpoint_message(6, 6, &[1; 32], CheckpointReason::Count, None)
        );
        assert_ne!(
            base,
            checkpoint_message(5, 7, &[1; 32], CheckpointReason::Count, None)
        );
        assert_ne!(
            base,
            checkpoint_message(5, 6, &[2; 32], CheckpointReason::Count, None)
        );
        assert_ne!(
            base,
            checkpoint_message(5, 6, &[1; 32], CheckpointReason::Daily, None)
        );
        let r = DeletedRange {
            files: vec!["a".into()],
            first_seq: 0,
            last_seq: 9,
            last_hash: "00".repeat(32),
        };
        let mut r2 = r.clone();
        r2.files = vec!["b".into()];
        assert_ne!(
            checkpoint_message(5, 6, &[1; 32], CheckpointReason::Retention, Some(&r)),
            checkpoint_message(5, 6, &[1; 32], CheckpointReason::Retention, Some(&r2))
        );
    }

    /// A log the daemon wrote while writes of programs could be held for
    /// a person: records that carry `approval`, `approver` and
    /// `replay_of`, the `control_held` action, a token a person allowed and
    /// one they denied, a held write of a plugin, and a signed checkpoint.
    /// Written by that code (16 lines, one checkpoint) and kept as it was.
    const OLD_LOG: &[u8] = include_bytes!("../testdata/access-log-before-2026-11-27.log");
    /// The time of its last line.
    const OLD_LOG_END: u64 = 1_795_683_616_000;

    #[test]
    fn a_log_with_held_allowed_and_denied_writes_from_before_still_verifies() {
        let old = std::str::from_utf8(OLD_LOG).unwrap();
        for what in [
            "\"action\":\"control_held\"",
            "\"approval\":\"once\",\"approver\":12",
            "\"approval\":\"denied\"",
            "\"approval\":\"no_approver\",\"replay_of\":6",
            "\"detail\":\"approval_timeout\"",
        ] {
            assert!(old.contains(what), "the fixture lost {what}");
        }
        let d = TempDir::new();
        let mut f = open_private_append(&d.0.join(LOG_NAME)).unwrap();
        f.write_all(OLD_LOG).unwrap();
        drop(f);
        let v = verify_log(&d.0, None);
        assert!(v.ok, "{}", v.message);
        assert_eq!(
            (v.records, v.checkpoints, v.signed_checkpoints, v.first_bad),
            (16, 1, 1, None)
        );
        // The daemon of today goes on after it, and the whole still verifies.
        let now = OLD_LOG_END + 1000;
        let mut log = AccessLog::open(&d.0, None, now).unwrap();
        let mut r = rec(0, AccessAction::Attach);
        r.time_ms = now;
        log.append(&r, now).unwrap();
        let v = verify_log(&d.0, None);
        assert!(v.ok, "{}", v.message);
        assert_eq!(v.records, 17);
    }
}
