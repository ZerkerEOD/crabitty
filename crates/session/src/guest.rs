//! The other account's side of sharing (`ls --of OWNER`, `attach --of
//! OWNER`): the owner's uid from the account name, the owner's shared
//! socket computed from that uid alone, and every check of the transport's
//! `connect_shared` (the folder must be the owner's, the server end must
//! run as the owner). A daemon is never started.
//!
//! Every way of not getting a hello ends in one text, so that the command
//! says no more than was asked: whether the owner shares at all, runs a
//! daemon, or lists this account is not told apart.

use std::path::Path;

use crabitty_config::sharing::Lookup;
use crabitty_core::launch::exit_code;
use crabitty_session_client::{Connection, HelloOptions};

/// The one refusal for every case without a hello.
pub(crate) fn refusal(name: &str) -> String {
    format!(
        "cannot reach {name}'s sessions: {name} is not sharing with this account, or has no \
         sessions running"
    )
}

/// The uid of the account `name` (`#N` is the number).
pub(crate) fn owner_uid(name: &str, lookup: &Lookup) -> Result<u32, String> {
    match lookup.resolve(name) {
        Ok(Some(uid)) => Ok(uid),
        Ok(None) => Err(format!("no account named {name}")),
        Err(_) => Err(format!("{name} could not be looked up")),
    }
}

/// A connection to the sessions `name` shares with this account, with the
/// hello `hello`; else the exit status (1) and the message.
pub(crate) fn connect(
    name: &str,
    base: &Path,
    lookup: &Lookup,
    hello: HelloOptions,
) -> Result<Connection, (u8, String)> {
    let uid = owner_uid(name, lookup).map_err(|m| (exit_code::FAILURE, m))?;
    let t = crabitty_session_transport::share::connect_shared(base, uid)
        .map_err(|_| (exit_code::FAILURE, refusal(name)))?;
    Connection::open(t, hello).map_err(|_| (exit_code::FAILURE, refusal(name)))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crabitty_session_proto::msg::ClientKind;

    fn lookup(dir: &Path) -> Lookup {
        let passwd = dir.join("passwd");
        std::fs::write(&passwd, "dana:x:1001:1001::/home/dana:/bin/sh\n").unwrap();
        Lookup {
            passwd,
            getent: Vec::new(),
            loginctl: Vec::new(),
            deadline: std::time::Duration::from_secs(2),
        }
    }

    #[test]
    fn every_way_without_a_hello_says_the_same() {
        let dir = crabitty_sessiond::testing::private_root().unwrap();
        let l = lookup(&dir);
        assert_eq!(owner_uid("dana", &l), Ok(1001));
        assert_eq!(owner_uid("#1002", &l), Ok(1002));
        assert_eq!(owner_uid("kim", &l), Err("no account named kim".into()));
        let hello = || HelloOptions::new(ClientKind::Test, "0.0.0");
        let base = dir.join("base");
        std::fs::create_dir(&base).unwrap();
        // No folder.
        let e = connect("dana", &base, &l, hello()).err().unwrap();
        assert_eq!(e, (1, refusal("dana")));
        // A folder that is not dana's (it is this test's).
        let me = crabitty_config::sharing::own_uid().unwrap();
        std::fs::create_dir(crabitty_session_transport::share::dir_for(&base, 1001)).unwrap();
        assert_eq!(
            connect("dana", &base, &l, hello()).err().unwrap(),
            (1, refusal("dana"))
        );
        // The account's own folder without a socket, and a socket that
        // closes before its hello.
        let own = crabitty_session_transport::share::dir_for(&base, me);
        std::fs::create_dir(&own).unwrap();
        let who = format!("#{me}");
        assert_eq!(
            connect(&who, &base, &l, hello()).err().unwrap(),
            (1, refusal(&who))
        );
        let listener = std::os::unix::net::UnixListener::bind(own.join("s")).unwrap();
        let t = std::thread::spawn(move || {
            let _ = listener.accept();
        });
        assert_eq!(
            connect(&who, &base, &l, hello()).err().unwrap(),
            (1, refusal(&who))
        );
        t.join().unwrap();
        // Unknown.
        assert_eq!(
            connect("kim", &base, &l, hello()).err().unwrap(),
            (1, "no account named kim".into())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
