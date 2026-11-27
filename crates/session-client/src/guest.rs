//! Reaching another account's sessions on this machine (`attach --of
//! OWNER`, `ls --of OWNER`, and a window of the GUI as a guest): the one
//! path every client takes, so that the checks stay together.
//!
//! 1. The name is checked for its form (an account name, or `#` and a
//!    number) before anything is looked up, then resolved to a uid once
//!    ([`GuestDialer::new`]).
//! 2. The owner's shared socket is computed from that uid alone; its
//!    folder must be a real folder of the owner with no write bit for
//!    anyone else, and after the connect the server end must run as the
//!    owner's uid (`session_transport::share::connect_shared`). Nothing is
//!    sent before that check.
//! 3. A daemon is never started.
//! 4. Every reconnect of an attachment dials through the same
//!    [`GuestDialer`]: the same uid, the same socket, the same checks.
//!
//! Every way of not getting a hello ends in one text ([`refusal`]), so
//! that a client says no more than was asked: whether the owner shares at
//! all, runs a daemon, or lists this account is not told apart.
//!
//! A connection made here also keeps the session's programs away from
//! this account's clipboard: the mirrors' engines refuse OSC 52 writes
//! and reads ([`Connection::set_engine_config`] enforces it for a guest
//! connection), since the daemon sends a guest no clipboard of its own.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crabitty_config::sharing::Lookup;
use crabitty_session_transport::{Transport, TransportError};

use crate::{Connection, Dialer, HelloOptions, Timing};

/// The one refusal for every case without a hello.
#[must_use]
pub fn refusal(name: &str) -> String {
    format!(
        "cannot reach {name}'s sessions: {name} is not sharing with this account, or has no \
         sessions running"
    )
}

/// The uid of the account `name` (`#N` is the number). The name's form is
/// checked first, so a name that is not one is never looked up.
///
/// # Errors
/// The name is root's, by its form or by the number the lookup gives; the
/// name is not an account's form; no account has it; the lookup failed.
pub fn owner_uid(name: &str, lookup: &Lookup) -> Result<u32, String> {
    use crabitty_config::sharing::{AccountRef, ROOT_GUEST_REFUSED, account_ref};
    // The list's own sentence about root is written for the owner.
    if let Ok(AccountRef::Uid(0) | AccountRef::Name("root")) = account_ref(name) {
        return Err(ROOT_GUEST_REFUSED.into());
    }
    if let Some(e) = crabitty_config::sharing::account_error(name) {
        return Err(e);
    }
    match lookup.resolve(name) {
        // Another name of root (a second passwd line with the number 0).
        Ok(Some(0)) => Err(ROOT_GUEST_REFUSED.into()),
        Ok(Some(uid)) => Ok(uid),
        Ok(None) => Err(format!("no account named {name}")),
        Err(_) => Err(format!("{name} could not be looked up")),
    }
}

/// How a [`GuestDialer`] reaches the socket: the transport's
/// `connect_shared`, or a test's stand-in.
pub type Reach =
    Arc<dyn Fn(&Path, u32) -> Result<Box<dyn Transport>, TransportError> + Send + Sync>;

/// Dials one account's shared socket, for the first connection and every
/// reconnect. Its [`Dialer::guest_of`] names the account as it was asked
/// for, which is how an attachment knows it is a guest's.
pub struct GuestDialer {
    owner: String,
    uid: u32,
    base: PathBuf,
    reach: Reach,
}

impl std::fmt::Debug for GuestDialer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuestDialer")
            .field("owner", &self.owner)
            .field("uid", &self.uid)
            .field("base", &self.base)
            .finish_non_exhaustive()
    }
}

impl GuestDialer {
    /// The dialer for the account `owner` (a name, or `#N`) whose shared
    /// socket lies under `base` (`session_transport::share::base()`).
    /// Resolves the name now, once; nothing is connected yet.
    ///
    /// # Errors
    /// The sentence to show: sharing is not built on this system, or the
    /// name is not an account's ([`owner_uid`]).
    pub fn new(owner: &str, base: PathBuf, lookup: &Lookup) -> Result<Self, String> {
        if let Some(m) = crabitty_config::sharing::platform_refusal(std::env::consts::OS) {
            return Err(m);
        }
        let uid = owner_uid(owner, lookup)?;
        Ok(Self {
            owner: owner.to_owned(),
            uid,
            base,
            reach: Arc::new(|base, uid| {
                crabitty_session_transport::share::connect_shared(base, uid)
            }),
        })
    }

    /// The same dialer reaching the socket through `reach` (tests: a
    /// server that reports another uid).
    #[doc(hidden)]
    #[must_use]
    pub fn with_reach(mut self, reach: Reach) -> Self {
        self.reach = reach;
        self
    }

    /// The account as it was asked for.
    #[must_use]
    pub fn owner(&self) -> &str {
        &self.owner
    }

    /// The account's uid, resolved once.
    #[must_use]
    pub fn uid(&self) -> u32 {
        self.uid
    }
}

impl Dialer for GuestDialer {
    fn dial(&self) -> Result<Box<dyn Transport>, TransportError> {
        (self.reach)(&self.base, self.uid)
    }

    fn guest_of(&self) -> Option<String> {
        Some(self.owner.clone())
    }
}

/// Connects through `d` and runs the hello. Every failure before a hello
/// (no folder, a folder that is not the owner's, no socket, refused,
/// closed, a server of another uid, a refused hello) is [`refusal`]; an
/// attachment made from the connection reconnects through `d`.
///
/// # Errors
/// The refusal sentence.
pub fn connect(
    d: Arc<GuestDialer>,
    hello: HelloOptions,
    timing: Timing,
) -> Result<Connection, String> {
    let owner = d.owner.clone();
    Connection::dial(d, hello, timing).map_err(|_| refusal(&owner))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::io::Read as _;
    use std::os::unix::fs::DirBuilderExt as _;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crabitty_session_proto::msg::ClientKind;
    use crabitty_session_transport::share::{PeerCred, SharedSocket, connect_shared_with, dir_for};

    fn me() -> u32 {
        crabitty_config::sharing::own_uid().unwrap()
    }

    fn private() -> PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        let p = std::env::temp_dir().join(format!(
            "gst-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::DirBuilder::new().mode(0o700).create(&p).unwrap();
        p
    }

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

    fn hello() -> HelloOptions {
        HelloOptions::new(ClientKind::Test, "0.0.0")
    }

    #[test]
    fn a_name_is_checked_before_it_is_looked_up() {
        let dir = private();
        let l = lookup(&dir);
        assert_eq!(owner_uid("dana", &l), Ok(1001));
        assert_eq!(owner_uid("#1002", &l), Ok(1002));
        assert_eq!(owner_uid("kim", &l), Err("no account named kim".into()));
        // Root has a sentence of its own on this side.
        for root in ["root", "#0"] {
            assert_eq!(
                owner_uid(root, &l),
                Err("the sessions of root cannot be reached from another account".into())
            );
        }
        // So has another name of the number 0, which only the lookup shows.
        let alias = Lookup {
            passwd: dir.join("passwd-alias"),
            ..lookup(&dir)
        };
        std::fs::write(
            &alias.passwd,
            "toor:x:0:0::/root:/bin/sh\ndana:x:1001:1001::/home/dana:/bin/sh\n",
        )
        .unwrap();
        assert_eq!(
            owner_uid("toor", &alias),
            Err("the sessions of root cannot be reached from another account".into())
        );
        assert_eq!(owner_uid("dana", &alias), Ok(1001));
        assert!(GuestDialer::new("toor", dir.clone(), &alias).is_err());
        // Not an account's form: refused with the form's own sentence,
        // and the passwd file is not even needed.
        let gone = Lookup {
            passwd: dir.join("missing"),
            ..lookup(&dir)
        };
        for bad in ["1001", "-x", "a b", "", "#", "#01"] {
            let e = owner_uid(bad, &gone).unwrap_err();
            assert!(!e.starts_with("no account"), "{bad:?}: {e}");
        }
        assert!(GuestDialer::new("1001", dir.clone(), &l).is_err());
        let d = GuestDialer::new("dana", dir.clone(), &l).unwrap();
        assert_eq!((d.owner(), d.uid()), ("dana", 1001));
        assert_eq!(d.guest_of().as_deref(), Some("dana"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_way_without_a_hello_says_the_same() {
        let dir = private();
        let l = lookup(&dir);
        let base = dir.join("base");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&base)
            .unwrap();
        let me = me();
        let dial = |who: &str| {
            let d = GuestDialer::new(who, base.clone(), &l).unwrap();
            connect(Arc::new(d), hello(), Timing::default()).err()
        };
        // No folder.
        assert_eq!(dial("dana"), Some(refusal("dana")));
        // A folder that is not dana's (it is this test's).
        std::fs::create_dir(dir_for(&base, 1001)).unwrap();
        assert_eq!(dial("dana"), Some(refusal("dana")));
        // The account's own folder without a socket, and a socket that
        // closes before its hello.
        let own = dir_for(&base, me);
        std::fs::DirBuilder::new().mode(0o700).create(&own).unwrap();
        let who = format!("#{me}");
        assert_eq!(dial(&who), Some(refusal(&who)));
        let listener = std::os::unix::net::UnixListener::bind(own.join("s")).unwrap();
        let t = std::thread::spawn(move || {
            let _ = listener.accept();
        });
        assert_eq!(dial(&who), Some(refusal(&who)));
        t.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The squatter's case: the folder is the owner's, a server answers,
    /// but it runs as another uid. The dialer every client uses refuses
    /// with the one sentence, and the server never reads a byte (no hello,
    /// nothing typed).
    #[test]
    fn a_server_that_is_not_the_owner_is_refused_and_told_nothing() {
        let dir = private();
        let l = lookup(&dir);
        let base = dir.join("base");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&base)
            .unwrap();
        let me = me();
        let socket = SharedSocket::create(&base, me).unwrap();
        let squatter = me.wrapping_add(1);
        let who = format!("#{me}");
        let d = GuestDialer::new(&who, base.clone(), &l)
            .unwrap()
            .with_reach(Arc::new(move |base, uid| {
                connect_shared_with(base, uid, &|_| {
                    Ok(PeerCred {
                        uid: squatter,
                        pid: None,
                    })
                })
            }));
        let d = Arc::new(d);
        assert!(matches!(d.dial(), Err(TransportError::Peer(_))));
        let (mut first, _) = socket.accept().unwrap().unwrap();
        assert_eq!(
            connect(d, hello(), Timing::default()).err(),
            Some(refusal(&who))
        );
        let (mut second, _) = socket.accept().unwrap().unwrap();
        for s in [&mut first, &mut second] {
            let mut got = Vec::new();
            s.read_to_end(&mut got).unwrap();
            assert!(got.is_empty(), "the server read {} bytes", got.len());
        }
        drop(socket);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
