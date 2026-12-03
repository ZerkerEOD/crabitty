//! Root reaching another account's sessions on this machine (`attach --of
//! ACCOUNT` and `ls --users` run as root).
//!
//! Root does not use an account's shared socket (root is never on a list).
//! It connects to the account's private socket, which the account's
//! service opens to root as a guest. Everything about that socket comes
//! from the account, so nothing is trusted because of a path:
//!
//! 1. Where: `/run/user/<uid>/<DIR_NAME>/<SESSION_SOCKET_NAME>.sock`, then
//!    every listening stream socket of that name in the kernel's list of
//!    bound Unix sockets ([`bound_sockets`]) whose file belongs to the uid,
//!    at most [`PER_ACCOUNT_MAX`] in all ([`candidates`]).
//! 2. Each one through `session_transport::share::connect_account`: the
//!    folder and the socket must be the account's and no link, and the
//!    server end must run as the account's uid before a byte is written.
//!    The first that passes is used; no service is ever started, and the
//!    shared socket is never tried.
//! 3. The account is named from that uid only, never from a path.
//!
//! The kernel's list is read by every account and holds names any account
//! chose, so [`bound_sockets`] is a parser of hostile input: bounded,
//! tolerant of odd names and cut lines. What it returns is only ever a
//! candidate for the checks of step 2.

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
    let paths = candidates(uid, &read_bound_sockets(), &owner_of);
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
}
