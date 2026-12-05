//! The body of the `windows_pipe_names` fuzz target, shared by the
//! cargo-fuzz project (`fuzz/fuzz_targets/windows_pipe_names.rs` includes
//! this file) and the stable replay (`tests/fuzz_replay.rs`).
//!
//! The bytes are a listing of `\\.\pipe\`: one name a line (invalid UTF-8
//! replaced). Each line is read as it is and behind the daemons' own name
//! prefix, so that the fuzzer reaches the account part without guessing the
//! prefix; the seeds hold only what follows it.
//!
//! A crash means one of these: the parser of the pipe names of this machine
//! (which every account can choose) panics; a name it accepts is not
//! exactly the pipe name a daemon of that account makes, so an
//! administrator's client could be sent to a pipe of another name or read
//! the account from text that is not a security identifier in canonical
//! form; or the list of daemons and accounts to ask is out of order, holds
//! one twice, holds SYSTEM, holds what no name gave, misses what a name
//! gave, or is longer than its limit.

use std::path::PathBuf;

use crabitty_config::sharing::{AccountId, SYSTEM_SID};
use crabitty_session_client::root_windows::{
    ACCOUNTS_MAX, NAME_MAX, PipeDaemon, accounts_from, daemons_from, pipe_daemon, pipe_sid,
};
use crabitty_session_transport::{ADMIN_SUFFIX, pipe_name};

/// Runs every check on `data`.
pub fn check(data: &[u8]) {
    let prefix = format!(
        "{}-{}-",
        crabitty_brand::DIR_NAME,
        crabitty_brand::SESSION_SOCKET_NAME
    );
    let mut names = Vec::new();
    for line in data.split(|&b| b == b'\n') {
        let line = String::from_utf8_lossy(line).into_owned();
        names.push(format!("{prefix}{line}"));
        names.push(line);
    }
    let found: Vec<PipeDaemon> = names.iter().filter_map(|n| one(n.as_str())).collect();
    lists(&names, &found);
}

/// One name: refused by both parsers, or accepted as a daemon whose parts
/// rebuild the name exactly, with a canonical security identifier.
fn one(name: &str) -> Option<PipeDaemon> {
    let sid = pipe_sid(name);
    let Some(d) = pipe_daemon(name) else {
        assert_eq!(sid, None, "{name:?}");
        return None;
    };
    assert_eq!(
        sid.as_deref(),
        (!d.elevated).then_some(d.sid.as_str()),
        "{name:?}"
    );
    let rebuilt = format!(
        "{}-{}-{}{}",
        crabitty_brand::DIR_NAME,
        crabitty_brand::SESSION_SOCKET_NAME,
        d.sid,
        if d.elevated { ADMIN_SUFFIX } else { "" }
    );
    assert_eq!(rebuilt, name);
    assert_eq!(
        pipe_name(&d.sid, d.elevated),
        PathBuf::from(format!(r"\\.\pipe\{name}"))
    );
    assert_eq!(
        AccountId::parse(&d.sid),
        Some(AccountId::Sid(d.sid.clone())),
        "{name:?}"
    );
    assert!(name.len() <= NAME_MAX + ADMIN_SUFFIX.len(), "{name:?}");
    Some(d)
}

/// The daemons and the accounts to ask, from every name: in order, each
/// once, without SYSTEM, only what a name gave, everything a name gave
/// (when it fits), at most `ACCOUNTS_MAX`.
fn lists(names: &[String], found: &[PipeDaemon]) {
    let daemons = daemons_from(names);
    assert!(daemons.len() <= ACCOUNTS_MAX);
    assert!(daemons.windows(2).all(|w| w[0] < w[1]), "{daemons:?}");
    for d in &daemons {
        assert_ne!(d.sid, SYSTEM_SID);
        assert!(found.contains(d), "{d:?}");
    }
    let wanted: Vec<&PipeDaemon> = found.iter().filter(|d| d.sid != SYSTEM_SID).collect();
    if wanted.len() <= ACCOUNTS_MAX {
        for &d in &wanted {
            assert!(daemons.contains(d), "{d:?} missing");
        }
    }
    let accounts = accounts_from(names);
    assert!(accounts.len() <= ACCOUNTS_MAX);
    assert!(accounts.windows(2).all(|w| w[0] < w[1]), "{accounts:?}");
    let ordinary: Vec<&str> = wanted
        .iter()
        .filter(|d| !d.elevated)
        .map(|d| d.sid.as_str())
        .collect();
    for a in &accounts {
        assert!(ordinary.contains(&a.as_str()), "{a:?}");
    }
    if ordinary.len() <= ACCOUNTS_MAX {
        for &s in &ordinary {
            assert!(accounts.iter().any(|a| a.as_str() == s), "{s:?} missing");
        }
    }
}
