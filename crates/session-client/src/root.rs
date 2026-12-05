//! Root reaching another account's sessions on this machine (`attach --of
//! ACCOUNT` and `ls --users` run as root).
//!
//! Root does not use an account's shared socket (root is never on a list).
//! It connects to the account's private socket, which the account's
//! service opens to root as a guest. Everything about that socket comes
//! from the account, so nothing is trusted because of a path:
//!
//! 1. Where, on Linux: `/run/user/<uid>/<DIR_NAME>/<SESSION_SOCKET_NAME>.sock`,
//!    then every listening stream socket of that name in the kernel's list
//!    of bound Unix sockets ([`bound_sockets`]) whose file belongs to the
//!    uid, at most [`PER_ACCOUNT_MAX`] in all ([`candidates`]). The
//!    accounts to ask are the numeric folders of `/run/user` and the owners
//!    of those sockets ([`accounts`]).
//!
//!    Where, on macOS (no `/run/user`, no list of bound sockets): the
//!    accounts to ask are the uids of the processes named like the service
//!    ([`daemon_accounts`]; the name is the process's own choice, so it
//!    only nominates the uid the kernel reports, and nominates nobody but
//!    that process's own account). For each, the socket the service binds
//!    with the default folders of the home the account database gives,
//!    then every `run-*` folder's socket directly under that state folder
//!    whose folder and socket belong to the account and are no link, at
//!    most [`PER_ACCOUNT_MAX`] in all ([`home_candidates`]): a host name
//!    that changed since the service started gives another `run-*`.
//! 2. Each one through `session_transport::share::connect_account`: the
//!    folder and the socket must be the account's and no link, and the
//!    server end must run as the account's uid before a byte is written.
//!    The first that passes is used; no service is ever started, and the
//!    shared socket is never tried.
//! 3. The account is named from that uid only, never from a path.
//!
//! The kernel's list is read by every account and holds names any account
//! chose, so [`bound_sockets`] is a parser of hostile input: bounded,
//! tolerant of odd names and cut lines. The names in an account's state
//! folder are that account's choice in the same way. What either gives is
//! only ever a candidate for the checks of step 2.

use std::ffi::OsString;
use std::io::Read as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crabitty_session_proto::msg::SessionInfo;
use crabitty_session_transport::{Transport, TransportError};

use crate::{ClientError, Connection, HelloOptions, Timing};

/// The kernel's list of bound Unix sockets.
pub const PROC_NET_UNIX: &str = "/proc/net/unix";
/// Most bytes read of that list.
pub const PROC_READ_MAX: usize = 4 << 20;
/// Most paths [`bound_sockets`] returns.
pub const PATHS_MAX: usize = 4096;
/// Most sockets tried for one account.
pub const PER_ACCOUNT_MAX: usize = 8;
/// Most accounts `ls --users` asks.
pub const ACCOUNTS_MAX: usize = 1024;
/// How long one account's service has for its hello in `ls --users`.
pub const LIST_HELLO: Duration = Duration::from_secs(3);
/// The longest path a Unix socket address holds (`sun_path` less its NUL).
const SUN_PATH_MAX: usize = 107;
/// `__SO_ACCEPTCON`: the socket listens.
const ACCEPTCON: u32 = 0x0001_0000;
/// `SOCK_STREAM`.
const STREAM: u32 = 1;
/// Most processes [`daemon_accounts`] looks at.
pub const PROCESSES_MAX: usize = 1 << 16;
/// Most names read from an account's state folder.
pub const ENTRIES_MAX: usize = 1024;
/// The start of the name of a per-host folder under the state folder
/// (the endpoint's `run-<key>`).
pub const RUN_PREFIX: &str = "run-";
/// The longest path a macOS socket address holds (`sun_path` less its
/// NUL).
const MAC_SUN_PATH_MAX: usize = 103;
/// The bytes of the service's name the process table keeps in its short
/// name field (`MAXCOMLEN` less its NUL): a name cut there still names it.
const SHORT_NAME_KEPT: usize = 15;

/// The file name of a service's private socket (`sessiond.sock`).
#[must_use]
pub fn socket_file_name() -> String {
    format!("{}.sock", crabitty_brand::SESSION_SOCKET_NAME)
}

/// Whether this process runs as root (its effective uid is 0).
#[must_use]
pub fn as_root() -> bool {
    crabitty_config::sharing::own_euid() == Some(0)
}

/// The paths in `text` (the kernel's list of bound Unix sockets) of the
/// listening stream sockets whose last component is `file_name`, in the
/// order of the list, each once, at most [`PATHS_MAX`].
///
/// A line counts when it has the seven fields before the path (slot,
/// reference count, protocol, flags, type, state, inode), its flags say
/// that the socket listens and its type is stream. The path is the rest of
/// the line after the inode and may hold spaces. Abstract names (`@`),
/// relative paths, paths longer than a socket address holds and paths with
/// a NUL are dropped. A name with a newline in it splits into two lines;
/// the second is a candidate at most, like every other path here.
#[must_use]
pub fn bound_sockets(text: &[u8], file_name: &str) -> Vec<PathBuf> {
    let text = &text[..text.len().min(PROC_READ_MAX)];
    let mut out: Vec<PathBuf> = Vec::new();
    for line in text.split(|b| *b == b'\n') {
        if out.len() >= PATHS_MAX {
            break;
        }
        let Some(path) = listening_path(line) else {
            continue;
        };
        if path.is_empty()
            || path.len() > SUN_PATH_MAX
            || path[0] != b'/'
            || path.contains(&0)
            || path.rsplit(|b| *b == b'/').next() != Some(file_name.as_bytes())
        {
            continue;
        }
        let p = PathBuf::from(std::ffi::OsStr::from_bytes(path));
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

/// The path of one line when it is a listening stream socket's.
fn listening_path(line: &[u8]) -> Option<&[u8]> {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let mut rest = line;
    let mut fields: [&[u8]; 7] = [&[]; 7];
    for f in &mut fields {
        let start = rest.iter().position(|b| *b != b' ')?;
        rest = &rest[start..];
        let end = rest.iter().position(|b| *b == b' ').unwrap_or(rest.len());
        *f = &rest[..end];
        rest = &rest[end..];
    }
    // The slot ends in a colon; flags and type are hexadecimal; the inode
    // is decimal.
    if fields[0].last() != Some(&b':') {
        return None;
    }
    let hex = |b: &[u8]| {
        std::str::from_utf8(b)
            .ok()
            .filter(|s| !s.is_empty() && s.len() <= 8)
            .and_then(|s| u32::from_str_radix(s, 16).ok())
    };
    let flags = hex(fields[3])?;
    let kind = hex(fields[4])?;
    if !fields[6].iter().all(u8::is_ascii_digit) {
        return None;
    }
    if flags & ACCEPTCON == 0 || kind != STREAM {
        return None;
    }
    let start = rest.iter().position(|b| *b != b' ')?;
    Some(&rest[start..])
}

/// The kernel's list, at most [`PROC_READ_MAX`] bytes; empty when it
/// cannot be read.
#[must_use]
pub fn read_bound_sockets() -> Vec<PathBuf> {
    let mut text = Vec::new();
    if let Ok(f) = std::fs::File::open(PROC_NET_UNIX) {
        let _ = f.take(PROC_READ_MAX as u64).read_to_end(&mut text);
    }
    bound_sockets(&text, &socket_file_name())
}

/// The owner of the file at `p` as `lstat` reports it.
#[must_use]
pub fn owner_of(p: &Path) -> Option<u32> {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::symlink_metadata(p).ok().map(|m| m.uid())
}

/// The sockets to try for the account `uid`: its runtime folder's first,
/// then those of `bound` whose file `owner` says is the account's, each
/// once, at most [`PER_ACCOUNT_MAX`].
#[must_use]
pub fn candidates(
    uid: u32,
    bound: &[PathBuf],
    owner: &dyn Fn(&Path) -> Option<u32>,
) -> Vec<PathBuf> {
    let first = Path::new("/run/user")
        .join(uid.to_string())
        .join(crabitty_brand::DIR_NAME)
        .join(socket_file_name());
    let mut out = vec![first];
    for p in bound {
        if out.len() >= PER_ACCOUNT_MAX {
            break;
        }
        if !out.contains(p) && owner(p) == Some(uid) {
            out.push(p.clone());
        }
    }
    out
}

/// The accounts other than root with a socket to try: the numeric folders
/// of `/run/user` (`runtime`) and the owners of `bound`, in uid order, at
/// most [`ACCOUNTS_MAX`].
#[must_use]
pub fn accounts(
    runtime: &[u32],
    bound: &[PathBuf],
    owner: &dyn Fn(&Path) -> Option<u32>,
) -> Vec<u32> {
    let mut uids: Vec<u32> = runtime
        .iter()
        .copied()
        .chain(bound.iter().filter_map(|p| owner(p)))
        .filter(|u| *u != 0 && *u != u32::MAX)
        .collect();
    uids.sort_unstable();
    uids.dedup();
    uids.truncate(ACCOUNTS_MAX);
    uids
}

/// The numeric folder names of `/run/user`.
#[must_use]
pub fn runtime_uids() -> Vec<u32> {
    let Ok(dir) = std::fs::read_dir("/run/user") else {
        return Vec::new();
    };
    dir.filter_map(Result::ok)
        .take(ACCOUNTS_MAX * 4)
        .filter_map(|e| {
            let n = e.file_name();
            let s = n.to_str()?;
            (s.bytes().all(|b| b.is_ascii_digit()) && !s.starts_with('0'))
                .then(|| s.parse().ok())
                .flatten()
        })
        .collect()
}

/// Whether `name` (a process's name as the process table keeps it) is
/// the service's: the whole name, or its start cut to the short name
/// field's length.
#[must_use]
pub fn is_daemon_name(name: &str) -> bool {
    let full = crabitty_brand::SESSION_BINARY_NAME;
    name == full || (name.len() >= SHORT_NAME_KEPT.min(full.len()) && full.starts_with(name))
}

/// The accounts other than root with a service to ask (macOS): the uid
/// of each process in `processes` (its effective uid as the kernel says
/// it, and its name) whose name is the service's ([`is_daemon_name`]), in
/// uid order, once each, at most [`ACCOUNTS_MAX`]. At most
/// [`PROCESSES_MAX`] processes are looked at.
#[must_use]
pub fn daemon_accounts(processes: &[(u32, Option<String>)]) -> Vec<u32> {
    let mut uids: Vec<u32> = processes
        .iter()
        .take(PROCESSES_MAX)
        .filter(|(_, name)| name.as_deref().is_some_and(is_daemon_name))
        .map(|(uid, _)| *uid)
        .filter(|u| *u != 0 && *u != u32::MAX)
        .collect();
    uids.sort_unstable();
    uids.dedup();
    uids.truncate(ACCOUNTS_MAX);
    uids
}

/// Every running process's effective uid and name (macOS: the process
/// table; elsewhere nothing), at most [`PROCESSES_MAX`]. A process that
/// ended, or that the system does not describe, is left out.
#[must_use]
pub fn read_processes() -> Vec<(u32, Option<String>)> {
    let Ok(pids) = crabitty_pty::process::all_pids() else {
        return Vec::new();
    };
    pids.into_iter()
        .take(PROCESSES_MAX)
        .filter_map(|pid| crabitty_pty::process::facts(pid).ok().flatten())
        .filter(|f| !f.ended)
        .map(|f| (f.euid, f.name))
        .collect()
}

/// What a path is, by `lstat` (a link is never followed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeKind {
    /// A real folder.
    Folder,
    /// A Unix socket.
    Socket,
    /// A symbolic link.
    Link,
    /// Anything else.
    Other,
}

/// A path's owner and kind, by `lstat`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Node {
    /// The owner's uid.
    pub uid: u32,
    /// What it is.
    pub kind: NodeKind,
}

/// The owner and kind of `p` as `lstat` reports them; `None` when there is
/// nothing there (or it cannot be read).
#[must_use]
pub fn node_of(p: &Path) -> Option<Node> {
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
    let m = std::fs::symlink_metadata(p).ok()?;
    let t = m.file_type();
    let kind = if t.is_symlink() {
        NodeKind::Link
    } else if t.is_dir() {
        NodeKind::Folder
    } else if t.is_socket() {
        NodeKind::Socket
    } else {
        NodeKind::Other
    };
    Some(Node { uid: m.uid(), kind })
}

/// The names directly in the folder `dir`, at most [`ENTRIES_MAX`] read;
/// empty when it cannot be read.
#[must_use]
pub fn names_in(dir: &Path) -> Vec<OsString> {
    let Ok(d) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    d.take(ENTRIES_MAX)
        .filter_map(Result::ok)
        .map(|e| e.file_name())
        .collect()
}

/// The places of a service started with only `HOME` set to `home` (the
/// default folders; what a launchd agent and a start from a login get):
/// its state folder and its socket on this machine.
#[must_use]
pub fn default_places(home: &Path) -> Option<(PathBuf, PathBuf)> {
    if !home.is_absolute() {
        return None;
    }
    let h = home.as_os_str().to_owned();
    let only_home = move |k: &str| (k == "HOME").then(|| h.clone());
    let dirs = crabitty_config::dirs::AppDirs::resolve(false, &only_home, None)?;
    let first = crabitty_session_transport::Endpoint::for_user(&dirs)
        .ok()?
        .path;
    Some((dirs.state, first))
}

/// The sockets to try for the account `uid` on macOS. `places` is
/// [`default_places`] of its home (none: nothing to try). The default
/// socket comes first; then, in name order, the socket of each folder
/// directly in the state folder whose name starts with [`RUN_PREFIX`],
/// when `node` says that folder is a real folder of the account and the
/// socket a socket of the account; each once, at most
/// [`PER_ACCOUNT_MAX`]. The state folder is listed (through `names`) only
/// when it is a real folder of the account.
#[must_use]
pub fn home_candidates(
    uid: u32,
    places: Option<(PathBuf, PathBuf)>,
    names: &dyn Fn(&Path) -> Vec<OsString>,
    node: &dyn Fn(&Path) -> Option<Node>,
) -> Vec<PathBuf> {
    let Some((state, first)) = places else {
        return Vec::new();
    };
    let mine = |p: &Path, kind: NodeKind| node(p) == Some(Node { uid, kind });
    let mut out = vec![first];
    if !mine(&state, NodeKind::Folder) {
        return out;
    }
    let mut found = names(&state);
    found.truncate(ENTRIES_MAX);
    found.sort();
    for name in found {
        if out.len() >= PER_ACCOUNT_MAX {
            break;
        }
        if !name.as_bytes().starts_with(RUN_PREFIX.as_bytes()) || name.as_bytes().contains(&b'/') {
            continue;
        }
        let dir = state.join(&name);
        let sock = dir.join(socket_file_name());
        if sock.as_os_str().len() > MAC_SUN_PATH_MAX || out.contains(&sock) {
            continue;
        }
        if mine(&dir, NodeKind::Folder) && mine(&sock, NodeKind::Socket) {
            out.push(sock);
        }
    }
    out
}

/// [`home_candidates`] of this machine: the home from the account
/// database, the folders and sockets as they are now.
#[must_use]
pub fn home_candidates_of(uid: u32) -> Vec<PathBuf> {
    let places = crabitty_pty::process::account_home(uid).and_then(|h| default_places(&h));
    home_candidates(uid, places, &names_in, &node_of)
}

/// The accounts `ls --users` asks on this machine, each with the sockets
/// to try, in uid order.
#[must_use]
pub fn survey() -> Vec<(u32, Vec<PathBuf>)> {
    #[cfg(target_os = "linux")]
    {
        let bound = read_bound_sockets();
        accounts(&runtime_uids(), &bound, &owner_of)
            .into_iter()
            .map(|uid| (uid, candidates(uid, &bound, &owner_of)))
            .collect()
    }
    #[cfg(not(target_os = "linux"))]
    {
        daemon_accounts(&read_processes())
            .into_iter()
            .map(|uid| (uid, home_candidates_of(uid)))
            .collect()
    }
}

/// The sockets to try for the account `uid` on this machine.
fn system_candidates(uid: u32) -> Vec<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        candidates(uid, &read_bound_sockets(), &owner_of)
    }
    #[cfg(not(target_os = "linux"))]
    {
        home_candidates_of(uid)
    }
}

/// How one socket is reached (`session_transport::share::connect_account`,
/// or a test's stand-in).
pub type ConnectAccount<'a> = dyn Fn(&Path, u32) -> Result<Box<dyn Transport>, TransportError> + 'a;

/// Reaches the account `uid` through the first of `paths` that passes
/// `connect`. Nothing there at all is [`TransportError::NotRunning`];
/// otherwise the last refusal that was not that.
///
/// # Errors
/// No socket passed.
pub fn reach_with(
    uid: u32,
    paths: &[PathBuf],
    connect: &ConnectAccount<'_>,
) -> Result<Box<dyn Transport>, TransportError> {
    let mut why = TransportError::NotRunning;
    for p in paths {
        match connect(p, uid) {
            Ok(t) => return Ok(t),
            Err(TransportError::NotRunning) => {}
            Err(e) => why = e,
        }
    }
    Err(why)
}

/// Reaches the account `uid` as root: the candidates of this machine, each
/// checked by `session_transport::share::connect_account`.
///
/// # Errors
/// No socket passed.
pub fn reach(uid: u32) -> Result<Box<dyn Transport>, TransportError> {
    let paths = system_candidates(uid);
    reach_with(
        uid,
        &paths,
        &crabitty_session_transport::share::connect_account,
    )
}

/// What one account's service said to root's `ls --users`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Listed {
    /// Its sessions (names cleaned).
    Sessions(Vec<SessionInfo>),
    /// It closed the connection before its hello's answer: a service that
    /// does not admit root.
    Older,
    /// Something else went wrong after the connection was made.
    Failed,
    /// No service answered at any of its sockets.
    Absent,
}

/// The sessions of the account `uid`, reached through `reach`, with the
/// hello `hello` (offered as to another account's service) and at most
/// [`LIST_HELLO`] for its answer.
#[must_use]
pub fn list_with(
    uid: u32,
    reach: &dyn Fn(u32) -> Result<Box<dyn Transport>, TransportError>,
    mut hello: HelloOptions,
) -> Listed {
    let t = match reach(uid) {
        Ok(t) => t,
        Err(TransportError::NotRunning) => return Listed::Absent,
        Err(_) => return Listed::Failed,
    };
    hello.features &= crate::FOREIGN_OFFER;
    let timing = Timing {
        hello: LIST_HELLO,
        request: LIST_HELLO,
        ..Timing::default()
    };
    match Connection::open_with(t, hello, timing) {
        Ok(mut c) => match c.list(false) {
            Ok(list) => Listed::Sessions(list),
            Err(_) => Listed::Failed,
        },
        Err(ClientError::Transport(_)) => Listed::Older,
        Err(_) => Listed::Failed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOCK: &str = "sessiond.sock";

    fn paths(v: &[&str]) -> Vec<PathBuf> {
        v.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn the_listening_stream_sockets_of_that_name_are_found() {
        let text = b"Num       RefCount Protocol Flags    Type St Inode Path\n\
0000000000000000: 00000002 00000000 00010000 0001 01 23114 /run/user/1000/app/sessiond.sock\n\
0000000000000000: 00000003 00000000 00000000 0001 03 23115 /run/user/1000/app/sessiond.sock\n\
0000000000000000: 00000002 00000000 00010000 0002 01 23116 /run/user/1001/app/sessiond.sock\n\
0000000000000000: 00000002 00000000 00010000 0001 01 23117 @/tmp/abstract/sessiond.sock\n\
0000000000000000: 00000002 00000000 00010000 0001 01 23118 /home/kim/.local/state/app/run-0123/sessiond.sock\n\
0000000000000000: 00000002 00000000 00010000 0001 01 23119 /run/user/1000/app/instance-1.sock\n\
0000000000000000: 00000002 00000000 00010000 0001 01 23120\n\
0000000000000000: 00000002 00000000 00010000 0001 01 23121 relative/sessiond.sock\n\
0000000000000000: 00000002 00000000 00010000 0001 01 23114 /run/user/1000/app/sessiond.sock\n";
        assert_eq!(
            bound_sockets(text, SOCK),
            paths(&[
                "/run/user/1000/app/sessiond.sock",
                "/home/kim/.local/state/app/run-0123/sessiond.sock",
            ])
        );
    }

    #[test]
    fn odd_names_and_cut_lines_are_tolerated() {
        // Spaces in a path; several spaces between fields; a carriage
        // return; a cut line; a name that is the file name of a folder
        // only; no trailing newline.
        let text =
            b"0000000000000000: 00000002 00000000 00010000 0001 01 1 /home/a b/sessiond.sock\r\n\
0000000000000000:   00000002 00000000   00010000 0001 01   2   /x/sessiond.sock\n\
0000000000000000: 00000002 00000000 0001\n\
0000000000000000: 00000002 00000000 00010000 0001 01 3 /x/sessiond.sock/y\n\
0000000000000000: zz 00000000 00010000 0001 01 4 /y/sessiond.sock\n\
0000000000000000 00000002 00000000 00010000 0001 01 5 /z/sessiond.sock\n\
0000000000000000: 00000002 00000000 00010000 0001 01 6a /w/sessiond.sock\n\
0000000000000000: 00000002 00000000 00010000 0001 01 7 /v/sessiond.sock";
        assert_eq!(
            bound_sockets(text, SOCK),
            paths(&[
                "/home/a b/sessiond.sock",
                "/x/sessiond.sock",
                "/y/sessiond.sock",
                "/v/sessiond.sock"
            ])
        );
        // Not UTF-8, a NUL, too long.
        let mut text =
            b"0000000000000000: 00000002 00000000 00010000 0001 01 1 /\xff\xfe/sessiond.sock\n"
                .to_vec();
        text.extend_from_slice(
            b"0000000000000000: 00000002 00000000 00010000 0001 01 1 /a\0b/sessiond.sock\n",
        );
        let long = format!("/{}/sessiond.sock", "d".repeat(100));
        text.extend_from_slice(
            format!("0000000000000000: 00000002 00000000 00010000 0001 01 1 {long}\n").as_bytes(),
        );
        let got = bound_sockets(&text, SOCK);
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].as_os_str().as_bytes(), b"/\xff\xfe/sessiond.sock");
        // Nothing at all, garbage, an empty file name.
        assert!(bound_sockets(b"", SOCK).is_empty());
        assert!(bound_sockets(&[0xff; 64], SOCK).is_empty());
        assert!(bound_sockets(b"\n\n\n", SOCK).is_empty());
    }

    #[test]
    fn a_name_with_a_newline_gives_a_candidate_at_most() {
        // A socket named so that its second half reads as a line of its
        // own: that line is a candidate, nothing more.
        let text = b"0000000000000000: 00000002 00000000 00010000 0001 01 1 /home/eve/x\n\
0000000000000000: 00000002 00000000 00010000 0001 01 1 /run/user/1000/app/sessiond.sock\n";
        assert_eq!(
            bound_sockets(text, SOCK),
            paths(&["/run/user/1000/app/sessiond.sock"])
        );
    }

    #[test]
    fn the_list_and_its_paths_are_bounded() {
        let mut text = Vec::new();
        for i in 0..PATHS_MAX + 10 {
            text.extend_from_slice(
                format!("0000000000000000: 00000002 00000000 00010000 0001 01 {i} /p/{i}/sessiond.sock\n")
                    .as_bytes(),
            );
        }
        assert_eq!(bound_sockets(&text, SOCK).len(), PATHS_MAX);
        // More than the limit of bytes: the rest is not read.
        let line = b"0000000000000000: 00000002 00000000 00010000 0001 01 1 /q/sessiond.sock\n";
        let mut big = vec![b' '; PROC_READ_MAX];
        big.push(b'\n');
        big.extend_from_slice(line);
        assert!(bound_sockets(&big, SOCK).is_empty());
    }

    #[test]
    fn the_runtime_folders_socket_comes_first_then_the_accounts_own_up_to_the_limit() {
        let first = Path::new("/run/user/1001")
            .join(crabitty_brand::DIR_NAME)
            .join(socket_file_name());
        let mut bound = vec![first.clone(), PathBuf::from("/a/sessiond.sock")];
        for i in 0..20 {
            bound.push(PathBuf::from(format!("/b{i}/sessiond.sock")));
        }
        bound.push(PathBuf::from("/c/sessiond.sock"));
        let owner = |p: &Path| {
            if p == Path::new("/a/sessiond.sock") {
                Some(1002)
            } else {
                Some(1001)
            }
        };
        let c = candidates(1001, &bound, &owner);
        assert_eq!(c.len(), PER_ACCOUNT_MAX);
        assert_eq!(c[0], first);
        assert_eq!(c[1], PathBuf::from("/b0/sessiond.sock"));
        assert!(!c.contains(&PathBuf::from("/a/sessiond.sock")));
        // Another account's sockets are never its candidates.
        let c = candidates(1002, &bound, &owner);
        assert_eq!(c.len(), 2);
        assert_eq!(c[1], PathBuf::from("/a/sessiond.sock"));
        // A file nobody owns (gone): not tried.
        assert_eq!(candidates(1001, &bound, &|_| None).len(), 1);
    }

    #[test]
    fn the_accounts_to_ask_are_every_uid_but_roots_once_each() {
        let bound = paths(&["/a/sessiond.sock", "/b/sessiond.sock", "/c/sessiond.sock"]);
        let owner = |p: &Path| match p.to_str() {
            Some("/a/sessiond.sock") => Some(1003),
            Some("/b/sessiond.sock") => Some(0),
            _ => None,
        };
        assert_eq!(
            accounts(&[1001, 0, 1003, 1001], &bound, &owner),
            [1001, 1003]
        );
    }

    #[test]
    fn the_first_socket_that_passes_is_used_and_the_telling_refusal_kept() {
        use std::sync::Mutex;
        let tried = Mutex::new(Vec::new());
        let ps = paths(&["/1/sessiond.sock", "/2/sessiond.sock", "/3/sessiond.sock"]);
        let connect = |p: &Path, uid: u32| -> Result<Box<dyn Transport>, TransportError> {
            tried.lock().unwrap().push((p.to_path_buf(), uid));
            match p.to_str() {
                Some("/1/sessiond.sock") => Err(TransportError::NotRunning),
                Some("/2/sessiond.sock") => Err(TransportError::Peer("uid 5".into())),
                _ => Err(TransportError::NotRunning),
            }
        };
        let e = reach_with(1001, &ps, &connect).err().unwrap();
        assert!(matches!(e, TransportError::Peer(_)), "{e:?}");
        assert_eq!(tried.lock().unwrap().len(), 3);
        assert!(tried.lock().unwrap().iter().all(|(_, u)| *u == 1001));
        let none = |_: &Path, _: u32| -> Result<Box<dyn Transport>, TransportError> {
            Err(TransportError::NotRunning)
        };
        assert!(matches!(
            reach_with(1001, &ps, &none),
            Err(TransportError::NotRunning)
        ));
        assert!(matches!(
            reach_with(1001, &[], &none),
            Err(TransportError::NotRunning)
        ));
    }

    /// `ls --users` on a service that closes the connection unread (a
    /// build that does not admit root), and on one that answers garbage.
    #[test]
    fn a_service_that_drops_root_unread_is_an_older_one() {
        use std::io::Write as _;
        use std::os::unix::net::UnixStream;
        let hello = || HelloOptions::new(crabitty_session_proto::msg::ClientKind::Ctl, "0.0.0");
        let pair = || -> (Box<dyn Transport>, UnixStream) {
            let (a, b) = UnixStream::pair().unwrap();
            let peer = crabitty_session_transport::PeerInfo::root_guest(None);
            (
                crabitty_session_transport::share::guest_transport(a, peer),
                b,
            )
        };
        let (t, b) = pair();
        let t = std::sync::Mutex::new(Some(t));
        drop(b);
        let reach = |_: u32| t.lock().unwrap().take().ok_or(TransportError::NotRunning);
        assert_eq!(list_with(1001, &reach, hello()), Listed::Older);
        let (t, mut b) = pair();
        let t = std::sync::Mutex::new(Some(t));
        b.write_all(&[0xff; 64]).unwrap();
        let reach = |_: u32| t.lock().unwrap().take().ok_or(TransportError::NotRunning);
        assert_eq!(list_with(1001, &reach, hello()), Listed::Failed);
        let reach = |_: u32| -> Result<Box<dyn Transport>, TransportError> {
            Err(TransportError::NotRunning)
        };
        assert_eq!(list_with(1001, &reach, hello()), Listed::Absent);
        let reach = |_: u32| -> Result<Box<dyn Transport>, TransportError> {
            Err(TransportError::Peer("uid 5".into()))
        };
        assert_eq!(list_with(1001, &reach, hello()), Listed::Failed);
    }

    /// The accounts root asks on macOS. Broken, this would show root (or
    /// the "no uid" value) asked as an account, an account asked twice, a
    /// process of another name nominating its account, a short name cut by
    /// the process table missing the service, or no bound.
    #[test]
    fn the_accounts_to_ask_on_macos_are_the_uids_of_processes_named_like_the_service() {
        let full = crabitty_brand::SESSION_BINARY_NAME;
        let cut = &full[..SHORT_NAME_KEPT.min(full.len())];
        let p = |uid: u32, name: Option<&str>| (uid, name.map(str::to_owned));
        let procs = vec![
            p(1003, Some(full)),
            p(0, Some(full)),
            p(u32::MAX, Some(full)),
            p(1001, Some(full)),
            p(1001, Some(full)),
            p(1002, Some(cut)),
            p(1004, Some("zsh")),
            p(1005, None),
            // A name that only starts like the service's is not it.
            p(1006, Some(&full[..4])),
            // A longer name that starts with it is not it either.
            p(1007, Some(&format!("{full}x"))),
        ];
        assert_eq!(daemon_accounts(&procs), [1001, 1002, 1003]);
        assert!(is_daemon_name(full));
        assert!(!is_daemon_name(""));
        // Bounded: never more than the limit of accounts, and processes
        // beyond the limit of processes are not looked at.
        let many: Vec<(u32, Option<String>)> = (1..=(ACCOUNTS_MAX as u32 + 10))
            .map(|u| (u, Some(full.to_owned())))
            .collect();
        assert_eq!(daemon_accounts(&many).len(), ACCOUNTS_MAX);
        let mut late = vec![(1u32, Some("zsh".to_owned())); PROCESSES_MAX];
        late.push((1009, Some(full.to_owned())));
        assert!(daemon_accounts(&late).is_empty());
    }

    /// A made-up state folder of uid 1001 with its default socket's run
    /// folder and the folders and files listed by `entries`.
    struct Tree {
        state: PathBuf,
        first: PathBuf,
        nodes: Vec<(PathBuf, Node)>,
        names: Vec<OsString>,
    }

    impl Tree {
        fn new() -> Self {
            let state = PathBuf::from("/Users/dana/.local/state/app");
            let first = state.join("run-0000000000000001").join(SOCK);
            Self {
                state: state.clone(),
                first,
                nodes: vec![(
                    state,
                    Node {
                        uid: 1001,
                        kind: NodeKind::Folder,
                    },
                )],
                names: Vec::new(),
            }
        }

        /// A folder `name` in the state folder of `dir_owner` and kind
        /// `dir_kind`, holding a socket file of `sock_owner` and kind
        /// `sock_kind` (none: no socket).
        fn entry(
            mut self,
            name: &str,
            dir: (u32, NodeKind),
            sock: Option<(u32, NodeKind)>,
        ) -> Self {
            let d = self.state.join(name);
            self.names.push(OsString::from(name));
            self.nodes.push((
                d.clone(),
                Node {
                    uid: dir.0,
                    kind: dir.1,
                },
            ));
            if let Some((uid, kind)) = sock {
                self.nodes.push((d.join(SOCK), Node { uid, kind }));
            }
            self
        }

        fn candidates(&self, uid: u32) -> Vec<PathBuf> {
            let names = |p: &Path| {
                assert_eq!(p, self.state, "only the state folder is listed");
                self.names.clone()
            };
            let node = |p: &Path| self.nodes.iter().find(|(q, _)| q == p).map(|(_, n)| *n);
            home_candidates(
                uid,
                Some((self.state.clone(), self.first.clone())),
                &names,
                &node,
            )
        }
    }

    const MINE_DIR: (u32, NodeKind) = (1001, NodeKind::Folder);
    const MINE_SOCK: Option<(u32, NodeKind)> = Some((1001, NodeKind::Socket));

    /// The sockets root tries for one account on macOS. Broken, this would
    /// show a socket planted outside a `run-*` folder tried, a link (as
    /// the folder or as the socket) tried, a folder or socket of another
    /// account tried, the socket of a renamed `run-*` folder (a host name
    /// that changed) missed, the default socket not first, or no bound.
    #[test]
    fn the_sockets_tried_on_macos_are_the_default_then_the_accounts_own_run_folders() {
        let t = Tree::new()
            // A renamed run folder (another host name): tried.
            .entry("run-00000000000000ff", MINE_DIR, MINE_SOCK)
            // A socket planted in a folder of another name: not tried.
            .entry("evil", MINE_DIR, MINE_SOCK)
            // A link as the run folder: not tried.
            .entry("run-link", (1001, NodeKind::Link), MINE_SOCK)
            // A link as the socket: not tried.
            .entry("run-sock-link", MINE_DIR, Some((1001, NodeKind::Link)))
            // Another account's folder or socket: not tried.
            .entry("run-theirs", (1002, NodeKind::Folder), MINE_SOCK)
            .entry("run-their-sock", MINE_DIR, Some((1002, NodeKind::Socket)))
            // A file, not a socket: not tried.
            .entry("run-file", MINE_DIR, Some((1001, NodeKind::Other)))
            // A run folder without a socket: not tried.
            .entry("run-empty", MINE_DIR, None)
            // The default socket's own folder: once.
            .entry("run-0000000000000001", MINE_DIR, MINE_SOCK)
            // Another renamed folder, earlier by name.
            .entry("run-0000000000000002", MINE_DIR, MINE_SOCK);
        let got = t.candidates(1001);
        assert_eq!(
            got,
            [
                t.first.clone(),
                t.state.join("run-0000000000000002").join(SOCK),
                t.state.join("run-00000000000000ff").join(SOCK),
            ]
        );
        // For another account the same folder is no one's state folder
        // (not its own): only the default socket, which the connect
        // checks decide on.
        assert_eq!(t.candidates(1002), std::slice::from_ref(&t.first));
        // No home: nothing to try.
        assert!(home_candidates(1001, None, &|_| Vec::new(), &|_| None).is_empty());
    }

    /// Broken, this would show the state folder listed when it is a link
    /// or another account's (its names would then be someone else's), a
    /// path longer than a macOS socket address tried, or more than the
    /// limit of sockets tried.
    #[test]
    fn the_state_folder_is_listed_only_when_it_is_the_accounts_and_the_sockets_are_bounded() {
        let mut t = Tree::new();
        t.nodes[0].1.kind = NodeKind::Link;
        let t = t.entry("run-a", MINE_DIR, MINE_SOCK);
        assert_eq!(t.candidates(1001), std::slice::from_ref(&t.first));
        let mut t = Tree::new();
        t.nodes[0].1.uid = 1002;
        let t = t.entry("run-a", MINE_DIR, MINE_SOCK);
        assert_eq!(t.candidates(1001), std::slice::from_ref(&t.first));
        // Too long for a socket address.
        let t = Tree::new().entry(&format!("run-{}", "x".repeat(100)), MINE_DIR, MINE_SOCK);
        assert_eq!(t.candidates(1001), std::slice::from_ref(&t.first));
        // Many run folders: the limit, the default socket first.
        let mut t = Tree::new();
        for i in 0..40 {
            t = t.entry(&format!("run-{i:02}"), MINE_DIR, MINE_SOCK);
        }
        let got = t.candidates(1001);
        assert_eq!(got.len(), PER_ACCOUNT_MAX);
        assert_eq!(got[0], t.first);
        assert_eq!(got[1], t.state.join("run-00").join(SOCK));
    }

    /// The default places follow the folders a service started with only
    /// `HOME` set uses. Broken, this would show the state folder or the
    /// socket somewhere the service never binds, or a run folder whose
    /// name does not start with the prefix the listing looks for.
    #[test]
    fn the_default_places_are_the_services_own_under_the_home() {
        let home = Path::new("/Users/dana");
        let (state, first) = default_places(home).unwrap();
        assert_eq!(
            state,
            home.join(".local")
                .join("state")
                .join(crabitty_brand::DIR_NAME)
        );
        assert_eq!(first.file_name().unwrap(), socket_file_name().as_str());
        let run = first.parent().unwrap();
        assert_eq!(run.parent().unwrap(), state);
        assert!(
            run.file_name()
                .unwrap()
                .as_bytes()
                .starts_with(RUN_PREFIX.as_bytes()),
            "{first:?}"
        );
        assert_eq!(default_places(Path::new("relative")), None);
    }

    /// The real readers on a tree this test owns. Broken, this would show
    /// a link followed (a linked `run-*` folder tried), a socket of this
    /// account missed, or a file that is not a socket tried.
    #[test]
    fn the_real_readers_follow_no_link() {
        use std::os::unix::net::UnixListener;
        let own = crabitty_config::sharing::own_euid().unwrap();
        let base = std::env::temp_dir().join(format!("rc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let state = base.join("s");
        let run = state.join("run-b");
        std::fs::create_dir_all(&run).unwrap();
        let _sock = UnixListener::bind(run.join(SOCK)).unwrap();
        std::fs::create_dir_all(state.join("run-c")).unwrap();
        std::fs::write(state.join("run-c").join(SOCK), b"").unwrap();
        std::os::unix::fs::symlink(&run, state.join("run-a")).unwrap();
        let first = state.join("run-z").join(SOCK);
        let got = home_candidates(
            own,
            Some((state.clone(), first.clone())),
            &names_in,
            &node_of,
        );
        assert_eq!(got, [first, run.join(SOCK)]);
        assert_eq!(
            node_of(&state.join("run-a")).map(|n| n.kind),
            Some(NodeKind::Link)
        );
        assert_eq!(node_of(&base.join("none")), None);
        let _ = std::fs::remove_dir_all(&base);
    }
}
