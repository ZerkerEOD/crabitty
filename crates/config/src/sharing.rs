//! `[sharing]`: the other accounts of this machine that may attach to the
//! owner's sessions, the checks on that list, and how an account name
//! becomes a uid.
//!
//! The list describes this machine and is never synced
//! ([`crate::placement::HOST_ONLY`]). Whether a listed account exists is
//! not validation: a deleted account must not stop a config from loading.
//! [`resolve_list`] gives each entry its state instead.
//!
//! The lookup lives here, below every crate that needs it: the session
//! daemon, the control commands and the clients all depend on this crate
//! already, and the list's own checks need the same rule for the form of a
//! name. The workspace has no user-database call (it would need `unsafe`),
//! so [`Lookup`] reads the passwd file and, for accounts from other
//! sources, runs the system's `getent`.

use std::collections::BTreeSet;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Most entries of `sharing.accounts`.
pub const MAX_SHARED_ACCOUNTS: usize = 32;
/// Most session names of one entry.
pub const MAX_SHARED_SESSIONS: usize = 64;
/// Longest account name, in bytes.
pub const MAX_ACCOUNT_NAME_BYTES: usize = 64;
/// Longest session name, in bytes (the session protocol's limit).
pub const MAX_SESSION_NAME_BYTES: usize = 64;

/// How long a `getent` lookup may take.
pub const GETENT_DEADLINE: Duration = Duration::from_secs(2);

/// Most bytes read of a passwd file.
const MAX_PASSWD_BYTES: u64 = 8 * 1024 * 1024;
/// Most bytes kept of a `getent` or `loginctl` answer (one line is
/// expected).
const MAX_PROGRAM_OUTPUT: u64 = 16 * 1024;

/// What the list says about root.
pub const ROOT_REFUSED: &str =
    "root can already read every session on this machine; it cannot be listed";
/// What a client says to someone who asked for root's sessions (`--of
/// root`, or root in the window's account field): root is never on a
/// list, so its sessions are never reached from another account.
pub const ROOT_GUEST_REFUSED: &str = "the sessions of root cannot be reached from another account";
/// What the list says about an empty `sessions` array.
pub const EMPTY_SESSIONS: &str =
    "list at least one session, or remove `sessions` to share every session";

// ================================================================= model

/// `[sharing]`: other accounts of this machine that may attach to your
/// sessions. Empty by default.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Sharing {
    /// Other accounts on this machine that can attach to your sessions,
    /// and whether each can only watch or can also type. Whatever is typed
    /// in a session runs as you. This list is never synced to your other
    /// devices.
    #[schemars(length(max = 32))]
    pub accounts: Vec<SharedAccount>,
}

/// One entry of `sharing.accounts`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SharedAccount {
    /// The account: its name, or `#` and its number (such as `#1001`) for
    /// an account the system cannot look up by name.
    pub user: String,
    /// The most this account may do: watch, or watch and type.
    #[serde(default)]
    pub role: ShareRole,
    /// The sessions this account can attach to. When left out, every
    /// session. An empty list is an error.
    #[serde(default)]
    #[schemars(length(min = 1, max = 64))]
    pub sessions: Option<Vec<String>>,
}

impl SharedAccount {
    /// As the inline table the config file holds.
    pub fn to_value(&self) -> toml::Value {
        let mut t = toml::Table::new();
        t.insert("user".into(), toml::Value::String(self.user.clone()));
        t.insert(
            "role".into(),
            toml::Value::String(self.role.as_str().into()),
        );
        if let Some(sessions) = &self.sessions {
            t.insert(
                "sessions".into(),
                toml::Value::Array(sessions.iter().cloned().map(toml::Value::String).collect()),
            );
        }
        toml::Value::Table(t)
    }

    /// Whether this entry covers the session `name`.
    pub fn covers(&self, name: &str) -> bool {
        self.sessions
            .as_ref()
            .is_none_or(|s| s.iter().any(|n| n == name))
    }
}

/// `role` of an entry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum ShareRole {
    /// The account can watch.
    #[default]
    ReadOnly,
    /// The account can watch and type.
    ReadWrite,
}

impl ShareRole {
    /// The words of the config file, in the order the schema lists them.
    pub const WORDS: &'static [&'static str] = &["read-only", "read-write"];

    /// The word of the config file.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::ReadWrite => "read-write",
        }
    }

    /// The role a word of the config file names.
    pub fn parse(word: &str) -> Option<Self> {
        match word {
            "read-only" => Some(Self::ReadOnly),
            "read-write" => Some(Self::ReadWrite),
            _ => None,
        }
    }
}

/// `accounts` as the array the config file holds.
pub fn accounts_value(accounts: &[SharedAccount]) -> toml::Value {
    toml::Value::Array(accounts.iter().map(SharedAccount::to_value).collect())
}

/// The digest of a list: SHA-256 over every entry in order, its account,
/// its role and its sessions, each text with its length in front, so two
/// lists have the same digest only when they are the same list. The
/// session daemon reports the digest of the list it applied last, and
/// `access allow` and `access deny` compare it with the one of the list
/// they wrote, to know when the daemon has taken their change.
#[must_use]
pub fn list_digest(accounts: &[SharedAccount]) -> [u8; 32] {
    use sha2::{Digest as _, Sha256};
    fn text(out: &mut Vec<u8>, s: &str) {
        out.extend_from_slice(&(s.len() as u64).to_le_bytes());
        out.extend_from_slice(s.as_bytes());
    }
    let mut out = b"sharing.accounts 1\n".to_vec();
    out.extend_from_slice(&(accounts.len() as u64).to_le_bytes());
    for a in accounts {
        text(&mut out, &a.user);
        out.push(match a.role {
            ShareRole::ReadOnly => 0,
            ShareRole::ReadWrite => 1,
        });
        match &a.sessions {
            None => out.push(0),
            Some(names) => {
                out.push(1);
                out.extend_from_slice(&(names.len() as u64).to_le_bytes());
                for n in names {
                    text(&mut out, n);
                }
            }
        }
    }
    Sha256::digest(&out).into()
}

// ================================================================ checks

/// What an entry's `user` names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountRef<'a> {
    /// `#N`: the uid itself.
    Uid(u32),
    /// An account name.
    Name(&'a str),
    /// Windows: an account name with its domain, `DOMAIN\name` or
    /// `name@domain`.
    Qualified(&'a str),
    /// Windows: a security identifier, the Windows form of `#N` (the
    /// text as written; [`AccountId::parse`] gives its canonical form).
    Sid(&'a str),
}

/// What the list says about SYSTEM on Windows.
pub const SYSTEM_REFUSED: &str =
    "SYSTEM can already reach every session on this machine; it cannot be listed";
/// What a client on Windows says to someone who asked for SYSTEM's
/// sessions.
pub const SYSTEM_GUEST_REFUSED: &str =
    "the sessions of SYSTEM cannot be reached from another account";
/// Longest `DOMAIN\name` or `name@domain`, in bytes.
pub const MAX_QUALIFIED_NAME_BYTES: usize = 2 * MAX_ACCOUNT_NAME_BYTES + 1;

/// The form of an entry's `user`: a name of 1 to 64 bytes of ASCII
/// letters, digits, `.`, `_` and `-` that does not start with `-` and is
/// not digits only, or `#` and a decimal uid. Nothing else ever reaches a
/// lookup.
pub fn account_ref(user: &str) -> Result<AccountRef<'_>, String> {
    account_ref_for(user, cfg!(windows))
}

/// [`account_ref`] with the forms of Windows (`windows`) or of Linux and
/// macOS. On Windows an account is `name`, `DOMAIN\name`, `name@domain`
/// or a security identifier (`S-1-5-21-…`); a name or a domain may also
/// hold spaces (not first, not last) and a name `$` (not first); `#N` is
/// not a Windows account.
pub fn account_ref_for(user: &str, windows: bool) -> Result<AccountRef<'_>, String> {
    if windows {
        return windows_account_ref(user);
    }
    if let Some(number) = user.strip_prefix('#') {
        let canonical = !number.is_empty()
            && number.len() <= 10
            && number.bytes().all(|b| b.is_ascii_digit())
            && (number == "0" || !number.starts_with('0'));
        return match number.parse::<u32>() {
            // The highest number is the "no account" value of the system
            // calls, never an account.
            Ok(n) if canonical && n != u32::MAX => Ok(AccountRef::Uid(n)),
            _ => Err("after `#` comes an account number, such as `#1001`".into()),
        };
    }
    if user.is_empty() || user.len() > MAX_ACCOUNT_NAME_BYTES {
        return Err(format!(
            "an account name is 1 to {MAX_ACCOUNT_NAME_BYTES} bytes"
        ));
    }
    if user.starts_with('-')
        || !user
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(
            "an account name has only letters, digits, `.`, `_` and `-`, and does not start with `-`"
                .into(),
        );
    }
    if user.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "an account name cannot be only digits; for the account with that number write `#{user}`"
        ));
    }
    Ok(AccountRef::Name(user))
}

/// The Windows forms of an account (see [`account_ref_for`]).
fn windows_account_ref(user: &str) -> Result<AccountRef<'_>, String> {
    const FORMS: &str = "an account is a name, DOMAIN\\name, name@domain or a security identifier \
         (S-1-5-…)";
    if user.starts_with('#') {
        return Err(format!("on Windows {FORMS}, not `#` and a number"));
    }
    if user.get(..2).is_some_and(|p| p.eq_ignore_ascii_case("s-")) {
        return match sid_canonical(user) {
            Some(_) => Ok(AccountRef::Sid(user)),
            None => Err(format!("{user} is not a security identifier")),
        };
    }
    let part = |p: &str, name: bool| {
        !p.is_empty()
            && p.len() <= MAX_ACCOUNT_NAME_BYTES
            && !p.starts_with(['-', ' ', '$'])
            && !p.ends_with(' ')
            && p.bytes().all(|b| {
                b.is_ascii_alphanumeric()
                    || matches!(b, b'.' | b'_' | b'-' | b' ')
                    || (name && b == b'$')
            })
    };
    let bad = || {
        Err(format!(
            "{FORMS}; a name has letters, digits, `.`, `_`, `-`, spaces and `$`"
        ))
    };
    // A name or a domain longer than the limit is told as such, as on the
    // other systems, not as a fault of its form.
    let long = || {
        Err(format!(
            "an account name is 1 to {MAX_ACCOUNT_NAME_BYTES} bytes, and so is a domain"
        ))
    };
    match (user.split_once('\\'), user.split_once('@')) {
        (Some(_), Some(_)) => bad(),
        (Some((domain, name)), None) | (None, Some((name, domain))) => {
            if domain.len() > MAX_ACCOUNT_NAME_BYTES || name.len() > MAX_ACCOUNT_NAME_BYTES {
                long()
            } else if part(domain, false) && part(name, true) {
                Ok(AccountRef::Qualified(user))
            } else {
                bad()
            }
        }
        (None, None) => {
            if user.len() > MAX_ACCOUNT_NAME_BYTES {
                return long();
            }
            if !part(user, true) {
                return bad();
            }
            if user.bytes().all(|b| b.is_ascii_digit()) {
                return Err(
                    "an account name cannot be only digits; give its security identifier".into(),
                );
            }
            Ok(AccountRef::Name(user))
        }
    }
}

/// Whether `r` (Windows forms) names SYSTEM by its form: its SID, or
/// `SYSTEM` with or without `NT AUTHORITY\`.
fn names_system(r: AccountRef<'_>) -> bool {
    match r {
        AccountRef::Sid(s) => sid_canonical(s).as_deref() == Some(SYSTEM_SID),
        AccountRef::Name(n) => n.eq_ignore_ascii_case("SYSTEM"),
        AccountRef::Qualified(q) => q.eq_ignore_ascii_case("NT AUTHORITY\\SYSTEM"),
        AccountRef::Uid(_) => false,
    }
}

/// The SID of SYSTEM.
pub const SYSTEM_SID: &str = "S-1-5-18";

/// Whether `id` is the system's highest authority: uid 0, or SYSTEM's SID.
/// Also the key under which a session daemon keeps root, and on Windows an
/// elevated administrator or SYSTEM, as a guest (`#0`).
#[must_use]
pub fn is_root_id(id: &AccountId) -> bool {
    match id {
        AccountId::Uid(n) => *n == 0,
        AccountId::Sid(s) => s == SYSTEM_SID,
    }
}

/// An account of this machine as the system names it: a uid on Linux
/// and macOS, a security identifier (SID, such as `S-1-5-21-…-1001`) on
/// Windows. Shown as `#uid` or as the SID itself, the form a list entry
/// may use to name an account by number.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum AccountId {
    /// A Unix account's number.
    Uid(u32),
    /// A Windows account's security identifier, in its canonical text
    /// form (`S-` and decimal numbers).
    Sid(String),
}

/// Sub-authorities a SID may have (the system's limit).
const SID_MAX_SUB_AUTHORITIES: usize = 15;
/// The largest identifier authority (48 bits).
const SID_MAX_AUTHORITY: u64 = (1 << 48) - 1;

impl AccountId {
    /// Reads `#N` (a uid, as [`account_ref`] reads it) or a SID in text
    /// form (`S-1-…`, with at most 15 sub-authorities). `None` for
    /// anything else, an account name included.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        if text.starts_with('#') {
            return match account_ref_for(text, false) {
                Ok(AccountRef::Uid(n)) => Some(Self::Uid(n)),
                _ => None,
            };
        }
        sid_canonical(text).map(Self::Sid)
    }

    /// The uid, for a Unix account.
    #[must_use]
    pub fn uid(&self) -> Option<u32> {
        match self {
            Self::Uid(n) => Some(*n),
            Self::Sid(_) => None,
        }
    }
}

impl std::fmt::Display for AccountId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Uid(n) => write!(f, "#{n}"),
            Self::Sid(s) => f.write_str(s),
        }
    }
}

/// `text` as a SID in canonical form (`S-1-5-21-…`: an upper-case `S`,
/// revision 1, a decimal authority below 2^48 and 1 to 15 decimal
/// sub-authorities of 32 bits, no leading zeros), or `None`.
fn sid_canonical(text: &str) -> Option<String> {
    let rest = text
        .strip_prefix("S-")
        .or_else(|| text.strip_prefix("s-"))?;
    let mut parts = rest.split('-');
    let number = |p: &str| -> Option<u64> {
        let ok = !p.is_empty()
            && p.len() <= 20
            && p.bytes().all(|b| b.is_ascii_digit())
            && (p == "0" || !p.starts_with('0'));
        if ok { p.parse().ok() } else { None }
    };
    if number(parts.next()?)? != 1 {
        return None;
    }
    let authority = number(parts.next()?)?;
    if authority > SID_MAX_AUTHORITY {
        return None;
    }
    let mut out = format!("S-1-{authority}");
    let mut subs = 0;
    for p in parts {
        let n = u32::try_from(number(p)?).ok()?;
        subs += 1;
        if subs > SID_MAX_SUB_AUTHORITIES {
            return None;
        }
        out.push('-');
        out.push_str(&n.to_string());
    }
    (subs > 0).then_some(out)
}

/// Why sharing sessions with other accounts is not offered on `os` (a
/// `std::env::consts::OS` value), or `None` on Linux and macOS, the
/// systems with the shared socket, and on Windows, which has a shared
/// pipe. The one sentence for the `access` commands and for
/// every client of another account's sessions.
#[must_use]
pub fn platform_refusal(os: &str) -> Option<String> {
    let name = match os {
        "linux" | "macos" | "windows" => return None,
        "ios" => "iOS",
        "android" => "Android",
        "freebsd" => "FreeBSD",
        "openbsd" => "OpenBSD",
        "netbsd" => "NetBSD",
        "dragonfly" => "DragonFly BSD",
        "illumos" => "illumos",
        "solaris" => "Solaris",
        other => other,
    };
    Some(format!(
        "Sharing sessions with other accounts is not available on {name} yet."
    ))
}

/// Why `user` cannot be listed, or `None`: the form of [`account_ref`],
/// and never root (on Windows never SYSTEM, and never a security
/// identifier that is not one person's account).
pub fn account_error(user: &str) -> Option<String> {
    account_error_for(user, cfg!(windows))
}

/// [`account_error`] by the rules of Windows (`windows`) or of Linux and
/// macOS.
pub fn account_error_for(user: &str, windows: bool) -> Option<String> {
    match account_ref_for(user, windows) {
        Err(e) => Some(e),
        Ok(r) if windows && names_system(r) => Some(SYSTEM_REFUSED.into()),
        Ok(AccountRef::Sid(s)) if windows && !is_person_sid(s) => Some(format!(
            "{s} is not the security identifier of one person's account (S-1-5-21-…, or \
             S-1-12-1-… for a work or school account): a group or a built-in identity cannot be \
             listed"
        )),
        Ok(AccountRef::Uid(0) | AccountRef::Name("root")) if !windows => Some(ROOT_REFUSED.into()),
        Ok(_) => None,
    }
}

/// Whether the security identifier `sid` (already of the right form) can
/// be one person's account: a local or domain account (`S-1-5-21-…`) or a
/// work or school account (`S-1-12-1-…`). The built-in groups
/// (Administrators is `S-1-5-32-544`), Everyone (`S-1-1-0`), the service
/// identities and the like are never anyone's own account; listed, they
/// would open the shared pipe to everyone they hold.
fn is_person_sid(sid: &str) -> bool {
    sid_canonical(sid).is_some_and(|c| c.starts_with("S-1-5-21-") || c.starts_with("S-1-12-1-"))
}

/// Whether two entries' `user` name the same account by their text alone:
/// the same text on Linux and macOS; on Windows, where names do not
/// depend on case, the same text without regard to case, or the same
/// security identifier. Two names of one account that only a lookup can
/// tell apart (`dana` and `PC1\dana`) are told by [`resolve_list_ids`].
pub fn same_user(a: &str, b: &str) -> bool {
    same_user_for(a, b, cfg!(windows))
}

/// [`same_user`] by the rules of Windows (`windows`) or of Linux and
/// macOS.
pub fn same_user_for(a: &str, b: &str, windows: bool) -> bool {
    if !windows {
        return a == b;
    }
    match (sid_canonical(a), sid_canonical(b)) {
        (Some(x), Some(y)) => x == y,
        _ => a.eq_ignore_ascii_case(b),
    }
}

/// Why `user` cannot be the account whose sessions a client reaches (`--of
/// ACCOUNT`, the window's account field), or `None`: the form of
/// [`account_ref`], and never root ([`ROOT_GUEST_REFUSED`], the client's own
/// sentence, not the list's; on Windows never SYSTEM).
pub fn guest_account_error(user: &str) -> Option<String> {
    guest_account_error_for(user, cfg!(windows))
}

/// [`guest_account_error`] by the rules of Windows (`windows`) or of Linux
/// and macOS.
pub fn guest_account_error_for(user: &str, windows: bool) -> Option<String> {
    match account_ref_for(user, windows) {
        Err(e) => Some(e),
        Ok(r) if windows && names_system(r) => Some(SYSTEM_GUEST_REFUSED.into()),
        Ok(AccountRef::Uid(0) | AccountRef::Name("root")) if !windows => {
            Some(ROOT_GUEST_REFUSED.into())
        }
        Ok(_) => None,
    }
}

/// Why `name` cannot be listed under `sessions`, or `None`: a session name
/// is 1 to 64 bytes of ASCII letters, digits, `.`, `_` and `-`. Adopted
/// tmux sessions (`tmux:` names) cannot be listed.
pub fn session_name_error(name: &str) -> Option<String> {
    let ok = !name.is_empty()
        && name.len() <= MAX_SESSION_NAME_BYTES
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    (!ok).then(|| {
        format!("a session name is 1 to {MAX_SESSION_NAME_BYTES} letters, digits, `.`, `_` or `-`")
    })
}

/// Why `sessions` (present in an entry) is unusable, or `None`. An empty
/// list is an error and never means every session.
pub fn sessions_error(sessions: &[String]) -> Option<String> {
    if sessions.is_empty() {
        return Some(EMPTY_SESSIONS.into());
    }
    if sessions.len() > MAX_SHARED_SESSIONS {
        return Some(format!(
            "at most {MAX_SHARED_SESSIONS} sessions can be listed for one account"
        ));
    }
    let mut seen = BTreeSet::new();
    for name in sessions {
        if let Some(e) = session_name_error(name) {
            return Some(e);
        }
        if !seen.insert(name.as_str()) {
            return Some(format!("the session `{name}` is listed twice"));
        }
    }
    None
}

/// Why the list as a whole is unusable, or `None`.
pub fn accounts_error(accounts: &[SharedAccount]) -> Option<String> {
    if accounts.len() > MAX_SHARED_ACCOUNTS {
        return Some(format!(
            "at most {MAX_SHARED_ACCOUNTS} accounts can be listed"
        ));
    }
    for (i, a) in accounts.iter().enumerate() {
        let n = i + 1;
        if let Some(e) = account_error(&a.user) {
            return Some(format!("entry {n}: {e}"));
        }
        if accounts[..i].iter().any(|b| same_user(&b.user, &a.user)) {
            return Some(format!("entry {n}: `{}` is listed twice", a.user));
        }
        if let Some(e) = a.sessions.as_deref().and_then(sessions_error) {
            return Some(format!("entry {n}: {e}"));
        }
    }
    None
}

/// The model-level check of `[sharing]` (for configurations that did not
/// come from TOML, such as a decoded snapshot).
pub(crate) fn validate(config: &crate::Config) -> Result<(), String> {
    match accounts_error(&config.sharing.accounts) {
        Some(e) => Err(format!("`sharing.accounts`: {e}")),
        None => Ok(()),
    }
}

// ================================================================ passwd

/// One line of a passwd file (passwd(5):
/// `name:password:uid:gid:gecos:home:shell`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PasswdLine<'a> {
    /// The account name.
    pub name: &'a str,
    /// The uid.
    pub uid: u32,
    /// The home directory.
    pub home: &'a str,
    /// The login shell, as written.
    pub shell: &'a str,
}

/// Parses one passwd line; `None` for a line that does not have seven
/// fields or whose uid is not a number.
pub fn passwd_line(line: &str) -> Option<PasswdLine<'_>> {
    let f: Vec<&str> = line.split(':').collect();
    if f.len() != 7 {
        return None;
    }
    Some(PasswdLine {
        name: f[0],
        uid: f[2].parse().ok()?,
        home: f[5],
        shell: f[6],
    })
}

/// The uid of the first line of a passwd text whose name is `name`.
pub fn passwd_uid(text: &str, name: &str) -> Option<u32> {
    text.lines()
        .filter_map(passwd_line)
        .find(|l| l.name == name)
        .map(|l| l.uid)
}

/// The name of the first line of a passwd text whose uid is `uid`.
pub fn passwd_name(text: &str, uid: u32) -> Option<&str> {
    text.lines()
        .filter_map(passwd_line)
        .find(|l| l.uid == uid)
        .map(|l| l.name)
}

// ================================================================ lookup

/// Where account names are looked up. [`Lookup::system`] is this
/// machine's; tests point it at their own files and programs.
#[derive(Clone, Debug)]
pub struct Lookup {
    /// The passwd file.
    pub passwd: PathBuf,
    /// The `getent` programs to try, in order; the first that is a file
    /// is run. Absolute paths only: nothing is searched on `PATH`. A
    /// program whose file name is `id` is asked as `id(1)` instead (macOS,
    /// which has no `getent`; its `id` asks Directory Services).
    pub getent: Vec<PathBuf>,
    /// The `loginctl` programs to try, in the same way (whether an
    /// account's user manager stays after logout, [`Lookup::lingering`]).
    pub loginctl: Vec<PathBuf>,
    /// How long one of these programs may take before it is stopped.
    pub deadline: Duration,
}

impl Lookup {
    /// This machine's passwd file, `getent` (on macOS `id`, as macOS
    /// keeps its ordinary accounts in Directory Services, not in
    /// `/etc/passwd`, and has no `getent`) and `loginctl`.
    pub fn system() -> Self {
        Self {
            passwd: PathBuf::from("/etc/passwd"),
            getent: if cfg!(target_os = "macos") {
                vec![PathBuf::from("/usr/bin/id")]
            } else {
                vec![
                    PathBuf::from("/usr/bin/getent"),
                    PathBuf::from("/bin/getent"),
                ]
            },
            loginctl: vec![
                PathBuf::from("/usr/bin/loginctl"),
                PathBuf::from("/bin/loginctl"),
            ],
            deadline: GETENT_DEADLINE,
        }
    }

    /// The uid of a local account, or `None` when no source knows the
    /// name.
    ///
    /// 1. `#N` is the number.
    /// 2. The passwd file.
    /// 3. `getent passwd -- NAME`, with an empty environment, no shell and
    ///    a deadline. This finds accounts from directory services.
    ///
    /// An error is a `user` of the wrong form (`InvalidInput`; it never
    /// becomes an argument) or a `getent` that ran and did not answer
    /// (`TimedOut`, or `Other` for an exit status that is neither "found"
    /// nor "not found"). A caller should treat an error as "not known
    /// now", not as "no such account".
    pub fn resolve(&self, user: &str) -> io::Result<Option<u32>> {
        let name = match account_ref(user) {
            Ok(AccountRef::Uid(n)) => return Ok(Some(n)),
            Ok(AccountRef::Name(name)) => name,
            Ok(AccountRef::Qualified(_) | AccountRef::Sid(_)) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "this system names accounts by uid",
                ));
            }
            Err(e) => return Err(io::Error::new(io::ErrorKind::InvalidInput, e)),
        };
        if let Some(uid) = read_capped(&self.passwd)
            .as_deref()
            .and_then(|text| passwd_uid(text, name))
        {
            return Ok(Some(uid));
        }
        self.getent(name)
    }

    /// The name of the account `uid` in the passwd file, when it has the
    /// form of [`account_ref`]. Directory services are not asked, except
    /// through `id` where that is the lookup program (macOS, whose passwd
    /// file holds no ordinary account).
    pub fn name_of(&self, uid: u32) -> Option<String> {
        let plain = |name: &str| matches!(account_ref(name), Ok(AccountRef::Name(_)));
        if let Some(name) = read_capped(&self.passwd)
            .as_deref()
            .and_then(|text| passwd_name(text, uid).map(str::to_owned))
        {
            return plain(&name).then_some(name);
        }
        let program = first_program(&self.getent).filter(|p| is_id(p))?;
        let uid = uid.to_string();
        let (code, out) = run_bounded(program, &["-un", "--", &uid], self.deadline).ok()?;
        if code != Some(0) {
            return None;
        }
        let text = String::from_utf8_lossy(&out);
        let name = text.lines().next()?.trim();
        plain(name).then(|| name.to_owned())
    }

    /// `getent passwd -- NAME`. getent(1): exit status 0 with the entry on
    /// standard output, 2 when the key is not in the database. A key of
    /// digits only would be looked up as a uid, which is why
    /// [`account_ref`] refuses such a name before it gets here. Only a
    /// line for that very name is taken.
    fn getent(&self, name: &str) -> io::Result<Option<u32>> {
        let Some(program) = first_program(&self.getent) else {
            return Ok(None);
        };
        if is_id(program) {
            // id(1): `id -u -- NAME` prints the uid and exits 0; an
            // unknown name exits 1 (both BSD's and GNU's).
            let (code, out) = run_bounded(program, &["-u", "--", name], self.deadline)?;
            return match code {
                Some(0) => Ok(String::from_utf8_lossy(&out)
                    .lines()
                    .next()
                    .and_then(|l| l.trim().parse().ok())),
                Some(1) => Ok(None),
                _ => Err(io::Error::other("the account lookup failed")),
            };
        }
        let (code, out) = run_bounded(program, &["passwd", "--", name], self.deadline)?;
        match code {
            Some(0) => {
                let text = String::from_utf8_lossy(&out);
                Ok(text
                    .lines()
                    .filter_map(passwd_line)
                    .find(|l| l.name == name)
                    .map(|l| l.uid))
            }
            Some(2) => Ok(None),
            _ => Err(io::Error::other("the account lookup failed")),
        }
    }

    /// Whether the user manager of `uid` is kept after its last logout
    /// (`loginctl enable-linger`), so that a session daemon started by it
    /// keeps running: `loginctl show-user UID --property=Linger --value`
    /// (loginctl(1)), run as `getent` is. `None` when that cannot be told:
    /// no such program, no answer in time, a failure, or an answer that is
    /// neither `yes` nor `no`.
    pub fn lingering(&self, uid: u32) -> Option<bool> {
        let program = first_program(&self.loginctl)?;
        let uid = uid.to_string();
        let (code, out) = run_bounded(
            program,
            &["show-user", &uid, "--property=Linger", "--value"],
            self.deadline,
        )
        .ok()?;
        if code != Some(0) {
            return None;
        }
        match String::from_utf8_lossy(&out).trim() {
            "yes" => Some(true),
            "no" => Some(false),
            _ => None,
        }
    }
}

/// Whether the lookup program is `id(1)` (by its file name).
fn is_id(program: &Path) -> bool {
    program.file_name().is_some_and(|n| n == "id")
}

/// The first of `programs` that is an absolute path to a file.
fn first_program(programs: &[PathBuf]) -> Option<&Path> {
    programs
        .iter()
        .find(|p| p.is_absolute() && p.is_file())
        .map(PathBuf::as_path)
}

/// Runs `program` with `args`: no shell, an empty environment, `/` as its
/// directory, nothing on standard input, standard error dropped. Stopped
/// after `deadline`. Returns the exit code (`None` for a signal) and at
/// most [`MAX_PROGRAM_OUTPUT`] bytes of standard output.
fn run_bounded(
    program: &Path,
    args: &[&str],
    deadline: Duration,
) -> io::Result<(Option<i32>, Vec<u8>)> {
    let mut child = Command::new(program)
        .args(args)
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(io::Error::other("no output from the lookup"));
    };
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = (&mut stdout).take(MAX_PROGRAM_OUTPUT).read_to_end(&mut buf);
        // Anything more is read and dropped, so the program is never
        // left waiting on a full pipe.
        let _ = io::copy(&mut stdout, &mut io::sink());
        let _ = tx.send(buf);
    });
    let end = Instant::now() + deadline;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < end => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the lookup took too long",
                ));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        }
    };
    // The output ends when the program has gone, unless something it
    // started still holds the pipe: that is not waited for past the
    // deadline.
    let left = end
        .saturating_duration_since(Instant::now())
        .max(Duration::from_millis(100));
    let out = rx
        .recv_timeout(left)
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "the lookup took too long"))?;
    Ok((status.code(), out))
}

/// This process's real uid; `None` where there is none to ask (Windows).
pub fn own_uid() -> Option<u32> {
    #[cfg(unix)]
    {
        Some(rustix::process::getuid().as_raw())
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// This process's effective uid; `None` where there is none to ask
/// (Windows).
pub fn own_euid() -> Option<u32> {
    #[cfg(unix)]
    {
        Some(rustix::process::geteuid().as_raw())
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// [`Lookup::resolve`] on this machine's sources.
pub fn resolve_account(user: &str) -> io::Result<Option<u32>> {
    Lookup::system().resolve(user)
}

/// Reads a text file of at most [`MAX_PASSWD_BYTES`]; `None` when it
/// cannot be read. A longer file is cut at the limit (its last line may
/// then be partial and is not parsed as an account: it lacks fields or is
/// simply not the one asked for).
fn read_capped(path: &Path) -> Option<String> {
    let f = std::fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    f.take(MAX_PASSWD_BYTES).read_to_end(&mut buf).ok()?;
    if buf.len() as u64 == MAX_PASSWD_BYTES {
        // Drop the cut line.
        let keep = buf.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        buf.truncate(keep);
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

// ======================================================== resolved list

/// What an entry of the list is worth right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountState {
    /// The account exists and the entry counts.
    Active,
    /// No source knows the name. The entry does nothing.
    NoSuchAccount,
    /// An earlier entry names the same account. This one does nothing.
    Duplicate,
    /// The entry names the owner's own account. It does nothing.
    OwnAccount,
    /// The name belongs to uid 0. The entry does nothing.
    Root,
    /// The lookup ran and did not answer (it took too long or failed).
    /// The entry does nothing until a later lookup answers.
    LookupFailed,
    /// The system says the account is not one person's: a group, an
    /// alias, a well-known group, a computer or another kind (Windows,
    /// where a group's security identifier has the form of a person's).
    /// The entry does nothing.
    NotAPerson,
}

impl AccountState {
    /// Whether the entry admits its account.
    pub fn is_active(self) -> bool {
        self == Self::Active
    }

    /// The word of the `--json` output.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::NoSuchAccount => "no-such-account",
            Self::Duplicate => "duplicate",
            Self::OwnAccount => "own-account",
            Self::Root => "root",
            Self::LookupFailed => "lookup-failed",
            Self::NotAPerson => "not-a-person",
        }
    }
}

/// Why `user`, whose account the system says is not one person's, cannot
/// be listed (`access allow`).
#[must_use]
pub fn not_a_person_refused(user: &str) -> String {
    format!(
        "{user} is not one person's account: the system says it is a group or another kind of \
         account, and only a person's account can be listed. Nothing was changed."
    )
}

/// What the access log says of an entry whose account the system says is
/// not one person's.
#[must_use]
pub fn not_a_person_unused(user: &str) -> String {
    format!("{user} is not one person's account; the entry is not used")
}

/// An entry with its uid and state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedAccount {
    /// `user` as the config file has it.
    pub user: String,
    /// The uid, when a source knows the account (Linux and macOS).
    pub uid: Option<u32>,
    /// The account as the system names it, when a source knows it: the
    /// uid on Linux and macOS, the security identifier on Windows.
    pub id: Option<AccountId>,
    /// The entry's role.
    pub role: ShareRole,
    /// The entry's sessions; `None` is every session.
    pub sessions: Option<Vec<String>>,
    /// Whether the entry counts, and why not.
    pub state: AccountState,
}

/// Gives every entry of a validated list its uid and state, in file order.
/// `resolve` (normally [`Lookup::resolve`]) is asked once per entry. Of two
/// entries with the same uid the first that counts wins; an entry for uid 0
/// or for `own_uid` never counts, and neither does one whose lookup failed.
pub fn resolve_list(
    accounts: &[SharedAccount],
    own_uid: u32,
    resolve: &mut dyn FnMut(&str) -> io::Result<Option<u32>>,
) -> Vec<ResolvedAccount> {
    let mut active = BTreeSet::new();
    accounts
        .iter()
        .map(|a| {
            let (uid, state) = match resolve(&a.user) {
                Err(_) => (None, AccountState::LookupFailed),
                Ok(None) => (None, AccountState::NoSuchAccount),
                Ok(Some(0)) => (Some(0), AccountState::Root),
                Ok(Some(n)) if n == own_uid => (Some(n), AccountState::OwnAccount),
                Ok(Some(n)) if !active.insert(n) => (Some(n), AccountState::Duplicate),
                Ok(Some(n)) => (Some(n), AccountState::Active),
            };
            ResolvedAccount {
                user: a.user.clone(),
                uid,
                id: uid.map(AccountId::Uid),
                role: a.role,
                sessions: a.sessions.clone(),
                state,
            }
        })
        .collect()
}

/// How account names become account ids and back, on one system: the
/// passwd file and `getent` on Linux and macOS ([`Lookup`]), the
/// system's account lookup on Windows.
pub trait AccountIds {
    /// The account `user` names, or `None` when no source knows it. An
    /// error is "not known now", as for [`Lookup::resolve`], except one of
    /// the kind [`io::ErrorKind::Unsupported`]: the system knows the name,
    /// and it is not one person's account (on Windows a group or another
    /// kind given by its name, which has no identifier of a person's
    /// form to hand back).
    fn resolve_id(&self, user: &str) -> io::Result<Option<AccountId>>;
    /// The name to show for `id`, when the system knows one.
    fn name_of_id(&self, id: &AccountId) -> Option<String>;
    /// Whether the system says `id` is one person's account: `Some(true)`
    /// for a user's account, `Some(false)` for a group, an alias, a
    /// well-known group, a computer or any other kind, `None` when it
    /// cannot say (it does not know the account now, for example one of a
    /// directory that cannot be reached). An entry is left out only on
    /// `Some(false)`. Linux and macOS name only accounts by number, so
    /// there is nothing to ask.
    fn is_person(&self, id: &AccountId) -> Option<bool> {
        let _ = id;
        None
    }
}

impl AccountIds for Lookup {
    fn resolve_id(&self, user: &str) -> io::Result<Option<AccountId>> {
        self.resolve(user).map(|u| u.map(AccountId::Uid))
    }

    fn name_of_id(&self, id: &AccountId) -> Option<String> {
        id.uid().and_then(|u| self.name_of(u))
    }
}

/// [`resolve_list`] by account id, for every system: `own` is the owner's
/// own account, `resolve` gives each entry's id. Of two entries with the
/// same id the first that counts wins; an entry for the system's highest
/// authority ([`is_root_id`]) or for `own` never counts, and neither does
/// one whose lookup failed.
pub fn resolve_list_ids(
    accounts: &[SharedAccount],
    own: &AccountId,
    resolve: &mut dyn FnMut(&str) -> io::Result<Option<AccountId>>,
) -> Vec<ResolvedAccount> {
    resolve_list_checked(accounts, own, resolve, &mut |_| None)
}

/// [`resolve_list_ids`] that also asks `is_person` (normally
/// [`AccountIds::is_person`]) about each account found: one the system
/// says is not one person's ([`AccountState::NotAPerson`]) never counts
/// and takes no account's place. An answer of `None` (the system cannot
/// say) leaves the entry as [`resolve_list_ids`] has it.
pub fn resolve_list_checked(
    accounts: &[SharedAccount],
    own: &AccountId,
    resolve: &mut dyn FnMut(&str) -> io::Result<Option<AccountId>>,
    is_person: &mut dyn FnMut(&AccountId) -> Option<bool>,
) -> Vec<ResolvedAccount> {
    let mut active = BTreeSet::new();
    accounts
        .iter()
        .map(|a| {
            let (id, state) = match resolve(&a.user) {
                // The name is known and is no person's account.
                Err(e) if e.kind() == io::ErrorKind::Unsupported => {
                    (None, AccountState::NotAPerson)
                }
                Err(_) => (None, AccountState::LookupFailed),
                Ok(None) => (None, AccountState::NoSuchAccount),
                Ok(Some(id)) if is_root_id(&id) => (Some(id), AccountState::Root),
                Ok(Some(id)) if id == *own => (Some(id), AccountState::OwnAccount),
                Ok(Some(id)) if is_person(&id) == Some(false) => {
                    (Some(id), AccountState::NotAPerson)
                }
                Ok(Some(id)) if !active.insert(id.clone()) => (Some(id), AccountState::Duplicate),
                Ok(Some(id)) => (Some(id), AccountState::Active),
            };
            ResolvedAccount {
                user: a.user.clone(),
                uid: id.as_ref().and_then(AccountId::uid),
                id,
                role: a.role,
                sessions: a.sessions.clone(),
                state,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(user: &str) -> SharedAccount {
        SharedAccount {
            user: user.into(),
            role: ShareRole::ReadOnly,
            sessions: None,
        }
    }

    #[test]
    fn the_form_of_an_account() {
        for ok in [
            "dana",
            "d",
            "Dana.M_x-1",
            "a1",
            "1a",
            "_svc",
            &"x".repeat(64),
        ] {
            assert_eq!(account_ref_for(ok, false), Ok(AccountRef::Name(ok)), "{ok}");
        }
        for (text, n) in [("#0", 0), ("#1001", 1001), ("#4294967294", 4_294_967_294)] {
            assert_eq!(
                account_ref_for(text, false),
                Ok(AccountRef::Uid(n)),
                "{text}"
            );
        }
        for bad in [
            "",
            "-dana",
            "da na",
            "dana\n",
            "dana:x",
            "da/na",
            "dané",
            "da\0na",
            "$(id)",
            "1001",
            "0",
            "#",
            "#-1",
            "#+1",
            "#1 ",
            "#01",
            "#00",
            "#1x",
            "#4294967295",
            "#4294967296",
            "#99999999999",
            "##1",
            &"x".repeat(65),
        ] {
            assert!(account_ref_for(bad, false).is_err(), "{bad:?}");
        }
    }

    /// One sentence for every system without the shared socket or pipe,
    /// for the `access` commands and for the clients alike. Broken, this
    /// shows Windows refused again, or another system offered sharing.
    #[test]
    fn sharing_is_refused_by_name_on_every_other_system() {
        assert_eq!(platform_refusal("linux"), None);
        assert_eq!(platform_refusal("macos"), None);
        assert_eq!(platform_refusal("windows"), None);
        for (os, name) in [
            ("ios", "iOS"),
            ("android", "Android"),
            ("freebsd", "FreeBSD"),
            ("openbsd", "OpenBSD"),
            ("netbsd", "NetBSD"),
            ("dragonfly", "DragonFly BSD"),
            ("illumos", "illumos"),
            ("solaris", "Solaris"),
            ("haiku", "haiku"),
        ] {
            assert_eq!(
                platform_refusal(os).as_deref(),
                Some(
                    format!("Sharing sessions with other accounts is not available on {name} yet.")
                        .as_str()
                ),
                "{os}"
            );
        }
    }

    /// The rules of Linux and macOS, on every system. Broken, this shows
    /// root listed or reached as an account's sessions, or an ordinary
    /// account refused.
    #[test]
    fn root_is_never_listed() {
        let guest = |u: &str| guest_account_error_for(u, false);
        let list = |u: &str| account_error_for(u, false);
        assert_eq!(guest("root").as_deref(), Some(ROOT_GUEST_REFUSED));
        assert_eq!(guest("#0").as_deref(), Some(ROOT_GUEST_REFUSED));
        assert_eq!(guest("dana"), None);
        assert_eq!(guest("#1001"), None);
        assert_eq!(guest("1001"), list("1001"));
        assert!(guest("-x").is_some());
        assert_eq!(list("root").as_deref(), Some(ROOT_REFUSED));
        assert_eq!(list("#0").as_deref(), Some(ROOT_REFUSED));
        assert_eq!(list("dana"), None);
        assert_eq!(list("#1001"), None);
        assert_eq!(list("Root"), None);
        assert!(list("1001").unwrap().contains("#1001"));
        // On Linux and macOS a text in the form of a security identifier is
        // an account name like any other.
        assert_eq!(list("S-1-5-32-544"), None);
    }

    /// The rules of Windows, on every system. Broken, this shows SYSTEM
    /// listed on Windows or reached as an account's sessions, a group's
    /// security identifier (Administrators, Everyone) let onto the list,
    /// root refused there although it is an ordinary name, or a person's
    /// account refused.
    #[test]
    fn system_is_never_listed() {
        for system in ["SYSTEM", "system", "NT AUTHORITY\\SYSTEM", "S-1-5-18"] {
            assert_eq!(
                account_error_for(system, true).as_deref(),
                Some(SYSTEM_REFUSED)
            );
            assert_eq!(
                guest_account_error_for(system, true).as_deref(),
                Some(SYSTEM_GUEST_REFUSED)
            );
        }
        for group in [
            "S-1-5-32-544",
            "S-1-1-0",
            "S-1-5-11",
            "S-1-5-19",
            "S-1-5-80-1-2",
        ] {
            let e = account_error_for(group, true).unwrap_or_default();
            assert!(e.contains("a group or a built-in identity"), "{group}: {e}");
        }
        for ok in [
            "PC1\\dana",
            "dana",
            "root",
            "S-1-5-21-1-2-3-1001",
            "s-1-5-21-1-2-3-1001",
            "S-1-12-1-1-2-3-4",
        ] {
            assert_eq!(account_error_for(ok, true), None, "{ok}");
        }
        assert_eq!(guest_account_error_for("dana", true), None);
        assert!(account_error_for("#0", true).is_some());
        assert!(
            account_error_for("1001", true)
                .unwrap()
                .contains("security identifier")
        );
        // The system's own rules are the ones in force here.
        let here = account_error_for("1001", cfg!(windows));
        assert_eq!(account_error("1001"), here);
    }

    /// Broken, this shows one Windows account listed twice under two
    /// spellings of its name or its identifier, or Linux and macOS names
    /// that differ in case taken for one account.
    #[test]
    fn the_same_account_by_its_text() {
        assert!(same_user_for("dana", "dana", false));
        assert!(!same_user_for("dana", "Dana", false));
        assert!(same_user_for("dana", "Dana", true));
        assert!(same_user_for("PC1\\dana", "pc1\\DANA", true));
        assert!(same_user_for("S-1-5-21-9-1001", "s-1-5-21-9-1001", true));
        assert!(!same_user_for("dana", "PC1\\dana", true));
        assert!(!same_user_for("dana", "sam", true));
        let e = |u: &str| SharedAccount {
            user: u.into(),
            role: ShareRole::ReadOnly,
            sessions: None,
        };
        let twice = accounts_error(&[e("dana"), e("DANA")]);
        if cfg!(windows) {
            assert!(twice.unwrap().contains("entry 2"));
        } else {
            assert_eq!(twice, None);
        }
    }

    /// Broken, this shows a Windows name or domain over the limit refused
    /// without saying the limit.
    #[test]
    fn a_long_windows_name_is_told_by_its_length() {
        for long in [
            "x".repeat(65),
            format!("PC1\\{}", "n".repeat(65)),
            format!("{}\\dana", "d".repeat(65)),
            format!("{}@corp", "n".repeat(65)),
        ] {
            let e = account_ref_for(&long, true).unwrap_err();
            assert!(e.contains("1 to 64 bytes"), "{long}: {e}");
        }
        assert!(account_ref_for(&"x".repeat(64), true).is_ok());
        let longest = format!("{}\\{}", "d".repeat(64), "n".repeat(64));
        assert!(account_ref_for(&longest, true).is_ok());
    }

    #[test]
    fn session_names_and_lists() {
        for ok in ["build", "a", "A.b_c-1", &"s".repeat(64)] {
            assert_eq!(session_name_error(ok), None, "{ok}");
        }
        for bad in ["", "tmux:main", "a b", "a/b", "é", &"s".repeat(65)] {
            assert!(session_name_error(bad).is_some(), "{bad:?}");
        }
        let list = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
        assert_eq!(sessions_error(&list(&["build", "deploy"])), None);
        assert_eq!(sessions_error(&[]).as_deref(), Some(EMPTY_SESSIONS));
        assert!(
            sessions_error(&list(&["build", "build"]))
                .unwrap()
                .contains("twice")
        );
        assert!(sessions_error(&list(&["tmux:main"])).is_some());
        let many: Vec<String> = (0..65).map(|i| format!("s{i}")).collect();
        assert!(sessions_error(&many).unwrap().contains("64"));
        assert_eq!(sessions_error(&many[..64]), None);
    }

    #[test]
    fn the_list_as_a_whole() {
        assert_eq!(accounts_error(&[]), None);
        assert_eq!(accounts_error(&[entry("dana"), entry("sam")]), None);
        assert!(
            accounts_error(&[entry("dana"), entry("dana")])
                .unwrap()
                .contains("entry 2")
        );
        // Root by its name on Linux and macOS, SYSTEM on Windows.
        let (top, said) = if cfg!(windows) {
            ("SYSTEM", SYSTEM_REFUSED)
        } else {
            ("root", ROOT_REFUSED)
        };
        assert!(
            accounts_error(&[entry("dana"), entry(top)])
                .unwrap()
                .contains(said)
        );
        let mut empty = entry("dana");
        empty.sessions = Some(Vec::new());
        assert!(accounts_error(&[empty]).unwrap().contains(EMPTY_SESSIONS));
        let many: Vec<_> = (0..33).map(|i| entry(&format!("u{i}"))).collect();
        assert!(accounts_error(&many).unwrap().contains("32"));
        assert_eq!(accounts_error(&many[..32]), None);
    }

    const PASSWD: &str = "\
root:x:0:0::/root:/usr/bin/bash
# a comment
alex:x:1000:1000:Alex:/home/alex:/usr/bin/fish
dana:x:1001:1001::/home/dana:/bin/sh
toor:x:0:0::/root:/bin/sh
broken:x:notanumber:1:::
short:x:1002
dana:x:1009:1009::/home/other:/bin/sh
";

    #[test]
    fn passwd_lines() {
        assert_eq!(passwd_uid(PASSWD, "dana"), Some(1001));
        assert_eq!(passwd_uid(PASSWD, "alex"), Some(1000));
        assert_eq!(passwd_uid(PASSWD, "toor"), Some(0));
        assert_eq!(passwd_uid(PASSWD, "broken"), None);
        assert_eq!(passwd_uid(PASSWD, "short"), None);
        assert_eq!(passwd_uid(PASSWD, "kim"), None);
        assert_eq!(passwd_name(PASSWD, 1000), Some("alex"));
        assert_eq!(passwd_name(PASSWD, 0), Some("root"));
        assert_eq!(passwd_name(PASSWD, 4242), None);
        let l = passwd_line("alex:x:1000:1000:Alex:/home/alex:/usr/bin/fish").unwrap();
        assert_eq!((l.home, l.shell), ("/home/alex", "/usr/bin/fish"));
    }

    #[test]
    fn states_of_a_resolved_list() {
        let mut build = entry("sam");
        build.role = ShareRole::ReadWrite;
        build.sessions = Some(vec!["build".into()]);
        let list = [
            entry("dana"),
            build,
            entry("kim"),
            entry("#1001"),
            entry("alex"),
            entry("toor"),
            entry("#1000"),
        ];
        let mut asked = Vec::new();
        let got = resolve_list(&list, 1000, &mut |user| {
            asked.push(user.to_owned());
            Ok(match user {
                "dana" | "#1001" => Some(1001),
                "sam" => Some(1002),
                "alex" | "#1000" => Some(1000),
                "toor" => Some(0),
                _ => None,
            })
        });
        let states: Vec<_> = got
            .iter()
            .map(|a| (a.user.as_str(), a.uid, a.state))
            .collect();
        assert_eq!(
            states,
            [
                ("dana", Some(1001), AccountState::Active),
                ("sam", Some(1002), AccountState::Active),
                ("kim", None, AccountState::NoSuchAccount),
                ("#1001", Some(1001), AccountState::Duplicate),
                ("alex", Some(1000), AccountState::OwnAccount),
                ("toor", Some(0), AccountState::Root),
                ("#1000", Some(1000), AccountState::OwnAccount),
            ]
        );
        assert_eq!(asked.len(), list.len(), "one lookup per entry");
        assert_eq!(got[1].role, ShareRole::ReadWrite);
        assert_eq!(got[1].sessions.as_deref(), Some(&["build".to_owned()][..]));
        assert!(got[0].state.is_active() && !got[3].state.is_active());
        // An entry that does not count does not take the place of a later
        // one: with `kim` unknown first, a later entry of that uid counts.
        let got = resolve_list(&[entry("kim"), entry("dana")], 1000, &mut |user| {
            Ok((user == "dana").then_some(1001))
        });
        assert_eq!(got[1].state, AccountState::Active);
        // A lookup that did not answer is not "no such account", and it
        // takes no uid's place either.
        let got = resolve_list(&[entry("sam"), entry("#1002")], 1000, &mut |user| {
            if user == "sam" {
                Err(io::Error::new(io::ErrorKind::TimedOut, "slow"))
            } else {
                Ok(Some(1002))
            }
        });
        assert_eq!(
            got.iter().map(|a| (a.uid, a.state)).collect::<Vec<_>>(),
            [
                (None, AccountState::LookupFailed),
                (Some(1002), AccountState::Active)
            ]
        );
        assert_eq!(AccountState::LookupFailed.as_str(), "lookup-failed");
    }

    #[test]
    fn words_of_roles_and_states() {
        for word in ShareRole::WORDS {
            assert_eq!(ShareRole::parse(word).unwrap().as_str(), *word);
        }
        assert_eq!(ShareRole::parse("read_only"), None);
        assert_eq!(ShareRole::default(), ShareRole::ReadOnly);
        assert_eq!(AccountState::NoSuchAccount.as_str(), "no-such-account");
        assert_eq!(AccountState::OwnAccount.as_str(), "own-account");
        let mut e = entry("dana");
        assert!(e.covers("anything"));
        e.sessions = Some(vec!["build".into()]);
        assert!(e.covers("build") && !e.covers("deploy"));
        let value = accounts_value(&[e, entry("sam")]);
        let items = value.as_array().unwrap();
        assert_eq!(items[0]["user"].as_str(), Some("dana"));
        assert_eq!(items[0]["role"].as_str(), Some("read-only"));
        assert_eq!(items[0]["sessions"][0].as_str(), Some("build"));
        assert_eq!(items[0].as_table().unwrap().len(), 3);
        assert!(items[1].get("sessions").is_none());
    }
}

#[cfg(test)]
mod account_id_tests {
    use super::*;

    /// Broken, this shows a uid or a SID read wrongly, an account name
    /// taken for a number, or a malformed SID accepted.
    #[test]
    fn account_ids_are_read_strictly() {
        assert_eq!(AccountId::parse("#1001"), Some(AccountId::Uid(1001)));
        assert_eq!(AccountId::parse("#0"), Some(AccountId::Uid(0)));
        assert_eq!(
            AccountId::parse("S-1-5-21-3623811015-3361044348-30300820-1013"),
            Some(AccountId::Sid(
                "S-1-5-21-3623811015-3361044348-30300820-1013".into()
            ))
        );
        // The lower-case prefix is read and written in canonical form.
        assert_eq!(
            AccountId::parse("s-1-5-18"),
            Some(AccountId::Sid("S-1-5-18".into()))
        );
        for bad in [
            "",
            "alice",
            "#",
            "#01",
            "#4294967295",
            "S-1",
            "S-1-5",
            "S-2-5-18",
            "S-1-5-018",
            "S-1-5-4294967296",
            "S-1-281474976710656-1",
            "S-1-5-18-",
            "S-1-5--18",
            "S-1-5-x",
            "S-1-5-1-2-3-4-5-6-7-8-9-10-11-12-13-14-15-16",
        ] {
            assert_eq!(AccountId::parse(bad), None, "{bad:?}");
        }
        assert!(AccountId::parse("S-1-5-1-2-3-4-5-6-7-8-9-10-11-12-13-14-15").is_some());
    }

    /// Broken, this shows an account shown in a form that does not read
    /// back as the same account.
    #[test]
    fn account_ids_show_as_they_are_written() {
        for id in [
            AccountId::Uid(1001),
            AccountId::Sid("S-1-5-21-1-2-3-1001".into()),
        ] {
            assert_eq!(AccountId::parse(&id.to_string()), Some(id.clone()));
        }
        assert_eq!(AccountId::Uid(7).to_string(), "#7");
        assert_eq!(AccountId::Uid(7).uid(), Some(7));
        assert_eq!(AccountId::Sid("S-1-5-18".into()).uid(), None);
    }

    /// Broken, this shows a Windows account form refused (`DOMAIN\name`,
    /// `name@domain`, a SID, a name with a space), a malformed one
    /// accepted, or the Windows forms leaking into the Linux and macOS
    /// rule.
    #[test]
    fn windows_accounts_have_four_forms() {
        for (text, want) in [
            ("dana", AccountRef::Name("dana")),
            ("Dana Smith", AccountRef::Name("Dana Smith")),
            ("svc$", AccountRef::Name("svc$")),
            ("PC1\\dana", AccountRef::Qualified("PC1\\dana")),
            (
                "NT AUTHORITY\\SYSTEM",
                AccountRef::Qualified("NT AUTHORITY\\SYSTEM"),
            ),
            (
                "dana@corp.example",
                AccountRef::Qualified("dana@corp.example"),
            ),
            (
                "S-1-5-21-1-2-3-1001",
                AccountRef::Sid("S-1-5-21-1-2-3-1001"),
            ),
            ("s-1-5-18", AccountRef::Sid("s-1-5-18")),
        ] {
            assert_eq!(account_ref_for(text, true), Ok(want), "{text}");
        }
        for bad in [
            "",
            "#1001",
            "1001",
            " dana",
            "dana ",
            "-dana",
            "$dana",
            "a\\b\\c",
            "a\\b@c",
            "\\dana",
            "dana\\",
            "dana@",
            "@corp",
            "da/na",
            "da:na",
            "dané",
            "dana\n",
            "S-1-5",
            "S-1-5-x",
            "sé",
            &"x".repeat(65),
            &format!("{}\\{}", "d".repeat(64), "n".repeat(65)),
        ] {
            assert!(account_ref_for(bad, true).is_err(), "{bad:?}");
        }
        // The Linux and macOS rule is unchanged by them.
        for unix_only in ["PC1\\dana", "dana@corp", "Dana Smith"] {
            assert!(account_ref_for(unix_only, false).is_err(), "{unix_only:?}");
        }
        // Letters, digits and `-`: an account name there, not an identifier.
        assert_eq!(
            account_ref_for("S-1-5-18", false),
            Ok(AccountRef::Name("S-1-5-18"))
        );
        assert_eq!(account_ref_for("#1001", false), Ok(AccountRef::Uid(1001)));
        // SYSTEM by any of its forms.
        for system in ["SYSTEM", "system", "NT AUTHORITY\\SYSTEM", "S-1-5-18"] {
            assert!(
                names_system(account_ref_for(system, true).unwrap()),
                "{system}"
            );
        }
        assert!(!names_system(account_ref_for("dana", true).unwrap()));
        assert!(is_root_id(&AccountId::Uid(0)));
        assert!(is_root_id(&AccountId::Sid(SYSTEM_SID.into())));
        assert!(!is_root_id(&AccountId::Sid("S-1-5-21-1-2-3-500".into())));
    }

    /// Broken, this shows an entry of a security identifier admitted that
    /// names SYSTEM or the owner, a second entry of one account counted,
    /// or a failed lookup taking an account's place.
    #[test]
    fn a_list_resolves_by_account_id_on_every_system() {
        let e = |u: &str| SharedAccount {
            user: u.into(),
            role: ShareRole::ReadOnly,
            sessions: None,
        };
        let own = AccountId::Sid("S-1-5-21-9-1001".into());
        let list = [
            e("dana"),
            e("PC1\\dana"),
            e("me"),
            e("SYSTEM"),
            e("kim"),
            e("lee"),
            e("sam"),
        ];
        let got = resolve_list_ids(&list, &own, &mut |u| match u {
            "dana" | "PC1\\dana" => Ok(Some(AccountId::Sid("S-1-5-21-9-1002".into()))),
            "me" => Ok(Some(own.clone())),
            "SYSTEM" => Ok(Some(AccountId::Sid(SYSTEM_SID.into()))),
            "lee" => Err(io::Error::new(io::ErrorKind::TimedOut, "slow")),
            "sam" => Ok(Some(AccountId::Sid("S-1-5-21-9-1003".into()))),
            _ => Ok(None),
        });
        let states: Vec<_> = got.iter().map(|r| (r.user.as_str(), r.state)).collect();
        assert_eq!(
            states,
            [
                ("dana", AccountState::Active),
                ("PC1\\dana", AccountState::Duplicate),
                ("me", AccountState::OwnAccount),
                ("SYSTEM", AccountState::Root),
                ("kim", AccountState::NoSuchAccount),
                ("lee", AccountState::LookupFailed),
                ("sam", AccountState::Active),
            ]
        );
        assert!(got.iter().all(|r| r.uid.is_none()), "a SID has no uid");
        assert_eq!(got[6].id, Some(AccountId::Sid("S-1-5-21-9-1003".into())));
        // The uid form gives the same states as `resolve_list`, with both
        // the uid and the id filled.
        let by_uid = resolve_list(&[e("dana")], 1000, &mut |_| Ok(Some(1001)));
        let by_id = resolve_list_ids(&[e("dana")], &AccountId::Uid(1000), &mut |_| {
            Ok(Some(AccountId::Uid(1001)))
        });
        assert_eq!(by_uid, by_id);
        assert_eq!(by_uid[0].id, Some(AccountId::Uid(1001)));
    }

    /// Broken, an entry that names a group (Windows: the lookup says the
    /// name is known and is no person's account) is shown as an account
    /// that could not be looked up, or counts.
    #[test]
    fn a_name_the_system_says_is_no_person_does_not_count() {
        let e = |u: &str| SharedAccount {
            user: u.into(),
            role: ShareRole::ReadOnly,
            sessions: None,
        };
        let list = [e("staff"), e("dana")];
        let own = AccountId::Uid(1000);
        let mut resolve = |user: &str| match user {
            "staff" => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "a group, not one person's account",
            )),
            _ => Ok(Some(AccountId::Uid(1001))),
        };
        let got = resolve_list_checked(&list, &own, &mut resolve, &mut |_| None);
        assert_eq!(got[0].state, AccountState::NotAPerson);
        assert_eq!(got[0].id, None);
        assert_eq!(got[1].state, AccountState::Active);
    }

    /// Broken, this shows a group's security identifier, which has the
    /// form of a person's (`S-1-5-21-…`), counted as an account and so put
    /// into the shared pipe's access list, an entry the system cannot say
    /// anything about left out (an account of a directory that is offline
    /// must keep working), or a group's entry taking the place of a later
    /// entry.
    #[test]
    fn an_entry_the_system_says_is_no_person_does_not_count() {
        let e = |u: &str| SharedAccount {
            user: u.into(),
            role: ShareRole::ReadOnly,
            sessions: None,
        };
        let own = AccountId::Sid("S-1-5-21-9-1001".into());
        let group = "S-1-5-21-9-513";
        let offline = "S-1-5-21-77-1105";
        let list = [e(group), e("dana"), e(offline), e(group)];
        let dana = AccountId::Sid("S-1-5-21-9-1002".into());
        let mut asked = Vec::new();
        let got = resolve_list_checked(
            &list,
            &own,
            &mut |u| Ok(AccountId::parse(u).or_else(|| Some(dana.clone()))),
            &mut |id| {
                asked.push(id.to_string());
                match id {
                    AccountId::Sid(s) if s == group => Some(false),
                    AccountId::Sid(s) if s == offline => None,
                    _ => Some(true),
                }
            },
        );
        let states: Vec<_> = got.iter().map(|r| (r.user.as_str(), r.state)).collect();
        assert_eq!(
            states,
            [
                (group, AccountState::NotAPerson),
                ("dana", AccountState::Active),
                (offline, AccountState::Active),
                (group, AccountState::NotAPerson),
            ]
        );
        assert_eq!(got[0].id, Some(AccountId::Sid(group.into())));
        assert_eq!(asked.len(), 4, "every account found is asked about");
        assert_eq!(AccountState::NotAPerson.as_str(), "not-a-person");
        assert!(!AccountState::NotAPerson.is_active());
        // SYSTEM and the owner keep their own words before the question.
        let got = resolve_list_checked(
            &[e("SYSTEM"), e("me")],
            &own,
            &mut |u| match u {
                "SYSTEM" => Ok(Some(AccountId::Sid(SYSTEM_SID.into()))),
                _ => Ok(Some(own.clone())),
            },
            &mut |_| Some(false),
        );
        assert_eq!(
            got.iter().map(|r| r.state).collect::<Vec<_>>(),
            [AccountState::Root, AccountState::OwnAccount]
        );
        // The lookup of Linux and macOS cannot say, and leaves every entry
        // as it was.
        let lookup = Lookup {
            passwd: PathBuf::from("/nonexistent"),
            getent: Vec::new(),
            loginctl: Vec::new(),
            deadline: Duration::from_secs(1),
        };
        assert_eq!(lookup.is_person(&AccountId::Uid(1001)), None);
        let said = not_a_person_refused(group);
        assert!(said.contains("only a person's account can be listed"));
        assert!(not_a_person_unused(group).starts_with(group));
    }

    /// Broken, this shows two lists that differ (in an account, a role, a
    /// session, the order or the presence of `sessions`) given the same
    /// digest, so `access allow` would take the daemon's old list for the
    /// one it wrote, or one list given two digests.
    #[test]
    fn a_list_digest_tells_lists_apart() {
        let e = |u: &str, rw: bool, s: Option<&[&str]>| SharedAccount {
            user: u.into(),
            role: if rw {
                ShareRole::ReadWrite
            } else {
                ShareRole::ReadOnly
            },
            sessions: s.map(|s| s.iter().map(|n| (*n).to_owned()).collect()),
        };
        let base = vec![e("dana", false, None), e("sam", true, Some(&["build"]))];
        let variants = [
            vec![],
            vec![e("dana", false, None)],
            vec![e("dana", true, None), e("sam", true, Some(&["build"]))],
            vec![e("dana", false, None), e("sam", false, Some(&["build"]))],
            vec![e("dana", false, None), e("sam", true, None)],
            vec![e("dana", false, None), e("sam", true, Some(&["b", "x"]))],
            vec![e("dana", false, None), e("sam", true, Some(&[]))],
            vec![e("sam", true, Some(&["build"])), e("dana", false, None)],
            vec![e("dan", false, None), e("asam", true, Some(&["build"]))],
            vec![e("dana", false, Some(&["sam"])), e("build", true, None)],
        ];
        let mut seen = vec![list_digest(&base)];
        for v in &variants {
            let d = list_digest(v);
            assert!(!seen.contains(&d), "{v:?}");
            seen.push(d);
        }
    }
}
