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
//! Run as root, the dialer reaches the account's private socket instead
//! (`crate::root`): root is never on a list and never uses the shared
//! socket, and the account's service lets it in as a guest named root.
//! Everything else here holds for it as for any other account.
//!
//! On Windows the account is named by its security identifier: the name
//! (`name`, `DOMAIN\name`, `name@domain` or a SID) is resolved by the
//! system's account lookup once, the owner's shared pipe is computed from
//! that SID alone, and after the connect the pipe's owner must be that SID
//! before anything is sent (`session_transport::share::connect_shared_sid`).
//! An elevated administrator or SYSTEM reaches the account's private pipe
//! instead (`crate::root_windows`), as root does on Linux.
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

/// The one refusal of a root client for every case without a hello.
#[must_use]
pub fn root_refusal(name: &str) -> String {
    format!(
        "cannot reach {name}'s sessions: {name} has no background session service running, or \
         it runs an older version that does not admit root"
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

/// The security identifier of the account `name` on Windows, through
/// `ids` (the system's account lookup). The name's form is checked first,
/// so a name that is not one is never looked up; only a user's account
/// resolves.
///
/// # Errors
/// The name is SYSTEM's, by its form or by the SID the lookup gives; the
/// name is not an account's form; no account has it; the lookup failed.
pub fn owner_sid(
    name: &str,
    ids: &dyn crabitty_config::sharing::AccountIds,
) -> Result<String, String> {
    use crabitty_config::sharing::{
        AccountId, AccountRef, SYSTEM_GUEST_REFUSED, account_ref_for, is_root_id,
    };
    let system = match account_ref_for(name, true)? {
        AccountRef::Sid(s) => AccountId::parse(s).is_some_and(|id| is_root_id(&id)),
        AccountRef::Name(n) => n.eq_ignore_ascii_case("SYSTEM"),
        AccountRef::Qualified(q) => q.eq_ignore_ascii_case("NT AUTHORITY\\SYSTEM"),
        AccountRef::Uid(_) => false,
    };
    if system {
        return Err(SYSTEM_GUEST_REFUSED.into());
    }
    match ids.resolve_id(name) {
        Ok(Some(id)) if is_root_id(&id) => Err(SYSTEM_GUEST_REFUSED.into()),
        Ok(Some(AccountId::Sid(sid))) => Ok(sid),
        Ok(Some(AccountId::Uid(_)) | None) => Err(format!("no account named {name}")),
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
    as_root: bool,
    /// Windows: the account's security identifier (the uid is then
    /// `u32::MAX`, never a decision input).
    sid: Option<String>,
}

/// How root reaches an account (Linux and macOS; elsewhere sharing is
/// refused before a dialer exists).
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn root_reach() -> Reach {
    Arc::new(|_, uid| crate::root::reach(uid))
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn root_reach() -> Reach {
    Arc::new(|_, _| {
        Err(TransportError::Unsupported(
            "root reaching another account's sessions on this system",
        ))
    })
}

impl std::fmt::Debug for GuestDialer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuestDialer")
            .field("owner", &self.owner)
            .field("uid", &self.uid)
            .field("base", &self.base)
            .field("as_root", &self.as_root)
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
        #[cfg(windows)]
        let as_root = crate::root_windows::as_root();
        #[cfg(not(windows))]
        let as_root = crabitty_config::sharing::own_euid() == Some(0);
        Self::new_as(owner, base, lookup, as_root)
    }

    /// [`GuestDialer::new`] for a process that runs as root (`as_root`) or
    /// not: root reaches the account's private socket (`crate::root`),
    /// every other account its shared socket under `base`.
    #[doc(hidden)]
    pub fn new_as(
        owner: &str,
        base: PathBuf,
        lookup: &Lookup,
        as_root: bool,
    ) -> Result<Self, String> {
        if let Some(m) = crabitty_config::sharing::platform_refusal(std::env::consts::OS) {
            return Err(m);
        }
        #[cfg(windows)]
        {
            let _ = lookup;
            let sid = owner_sid(owner, &crabitty_session_transport::share::WindowsAccounts)?;
            let to = sid.clone();
            let reach: Reach = if as_root {
                Arc::new(move |_, _| crate::root_windows::reach(&to))
            } else {
                Arc::new(move |_, _| crabitty_session_transport::share::connect_shared_sid(&to))
            };
            Ok(Self {
                owner: owner.to_owned(),
                uid: u32::MAX,
                base,
                reach,
                as_root,
                sid: Some(sid),
            })
        }
        #[cfg(not(windows))]
        {
            let uid = owner_uid(owner, lookup)?;
            Ok(Self {
                owner: owner.to_owned(),
                uid,
                base,
                reach: if as_root {
                    root_reach()
                } else {
                    Arc::new(crabitty_session_transport::share::connect_shared)
                },
                as_root,
                sid: None,
            })
        }
    }

    /// Windows: the account's security identifier, resolved once.
    #[must_use]
    pub fn sid(&self) -> Option<&str> {
        self.sid.as_deref()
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

    /// Whether this dialer reaches the account as root.
    #[must_use]
    pub fn as_root(&self) -> bool {
        self.as_root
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
/// closed, a server of another uid, a refused hello) is [`refusal`], or
/// [`root_refusal`] for root; an attachment made from the connection
/// reconnects through `d`.
///
/// # Errors
/// The refusal sentence.
pub fn connect(
    d: Arc<GuestDialer>,
    hello: HelloOptions,
    timing: Timing,
) -> Result<Connection, String> {
    let owner = d.owner.clone();
    let say: fn(&str) -> String = if d.as_root { root_refusal } else { refusal };
    Connection::dial(d, hello, timing).map_err(|_| say(&owner))
}

#[cfg(test)]
mod sid_tests {
    use std::io;

    use crabitty_config::sharing::{AccountId, AccountIds, SYSTEM_GUEST_REFUSED};

    /// A stand-in for the system's lookup.
    struct Ids;

    impl AccountIds for Ids {
        fn resolve_id(&self, user: &str) -> io::Result<Option<AccountId>> {
            match user {
                "dana" | "PC1\\dana" => Ok(Some(AccountId::Sid("S-1-5-21-9-1002".into()))),
                "LocalSystem" => Ok(Some(AccountId::Sid("S-1-5-18".into()))),
                "slow" => Err(io::Error::new(io::ErrorKind::TimedOut, "slow")),
                "S-1-5-21-9-1003" => Ok(Some(AccountId::Sid("S-1-5-21-9-1003".into()))),
                _ => Ok(None),
            }
        }

        fn name_of_id(&self, _: &AccountId) -> Option<String> {
            None
        }
    }

    /// Broken, this shows a Windows account resolved to the wrong SID,
    /// SYSTEM reached by a name or a SID, a malformed name looked up, or a
    /// failed lookup taken for "no such account".
    #[test]
    fn a_windows_account_is_named_by_its_sid() {
        assert_eq!(
            super::owner_sid("dana", &Ids).as_deref(),
            Ok("S-1-5-21-9-1002")
        );
        assert_eq!(
            super::owner_sid("PC1\\dana", &Ids).as_deref(),
            Ok("S-1-5-21-9-1002")
        );
        assert_eq!(
            super::owner_sid("S-1-5-21-9-1003", &Ids).as_deref(),
            Ok("S-1-5-21-9-1003")
        );
        for system in ["SYSTEM", "NT AUTHORITY\\SYSTEM", "S-1-5-18", "LocalSystem"] {
            assert_eq!(
                super::owner_sid(system, &Ids).as_deref(),
                Err(SYSTEM_GUEST_REFUSED),
                "{system}"
            );
        }
        assert_eq!(
            super::owner_sid("kim", &Ids),
            Err("no account named kim".into())
        );
        assert_eq!(
            super::owner_sid("slow", &Ids),
            Err("slow could not be looked up".into())
        );
        assert!(super::owner_sid("#1001", &Ids).is_err());
        assert!(super::owner_sid("a\\b\\c", &Ids).is_err());
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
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

    /// Root's dialer: the account as asked for, so every guard of a guest
    /// client applies, and its own sentence when no hello comes.
    #[test]
    fn roots_dialer_is_a_guest_dialer_with_its_own_sentence() {
        let dir = private();
        let l = lookup(&dir);
        let d = GuestDialer::new_as("dana", dir.clone(), &l, true)
            .unwrap()
            .with_reach(Arc::new(|_, _| Err(TransportError::NotRunning)));
        assert!(d.as_root());
        assert_eq!(d.guest_of().as_deref(), Some("dana"));
        assert_eq!(
            connect(Arc::new(d), hello(), Timing::default()).err(),
            Some(root_refusal("dana"))
        );
        assert!(root_refusal("dana").ends_with("does not admit root"));
        // Root asking for root is refused before anything, as for anyone.
        for root in ["root", "#0"] {
            assert_eq!(
                GuestDialer::new_as(root, dir.clone(), &l, true)
                    .err()
                    .as_deref(),
                Some("the sessions of root cannot be reached from another account")
            );
        }
        let not_root = GuestDialer::new_as("dana", dir.clone(), &l, false).unwrap();
        assert!(!not_root.as_root());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A dialer of another account's service offers the guest features
    /// without images whatever the caller asked for, and a service that
    /// grants more than that is refused.
    #[test]
    fn another_accounts_service_is_offered_less_and_may_grant_no_more() {
        use crabitty_session_proto::msg::{ControlMsg, LimitSummary, Role};
        use crabitty_session_proto::{Decoder, Encoder, Limits, Message, features};
        use std::io::Write as _;
        use std::os::unix::net::UnixStream;
        let dir = private();
        let l = lookup(&dir);
        let (a, mut b) = UnixStream::pair().unwrap();
        let a = std::sync::Mutex::new(Some(a));
        let d = GuestDialer::new("dana", dir.clone(), &l)
            .unwrap()
            .with_reach(Arc::new(move |_, _| {
                let s = a.lock().unwrap().take().ok_or(TransportError::NotRunning)?;
                let peer = crabitty_session_transport::PeerInfo::root_guest(None);
                Ok(crabitty_session_transport::share::guest_transport(s, peer))
            }));
        let server = std::thread::spawn(move || {
            b.set_read_timeout(Some(std::time::Duration::from_secs(10)))
                .unwrap();
            let mut dec = Decoder::new(Limits::default());
            let mut buf = [0u8; 4096];
            let offered = loop {
                let n = b.read(&mut buf).unwrap();
                assert!(n > 0, "closed before the hello");
                dec.push(&buf[..n]).unwrap();
                if let Some(Message::Control(ControlMsg::ClientHello { features: f, .. })) =
                    dec.next().unwrap()
                {
                    break f;
                }
            };
            // Granted: what was offered, and images.
            let hello = ControlMsg::ServerHello {
                version: crabitty_session_proto::PROTO_VERSION.0,
                app_version: "0".into(),
                daemon_epoch: 1,
                host_label: "h".into(),
                daemon_key_id: None,
                conformance_rev: crabitty_vt_core::CONFORMANCE_REV,
                saved_state_version: crabitty_vt_core::snapshot::SAVED_STATE_VERSION,
                features: offered | features::IMAGES,
                max_frame: crabitty_session_proto::MIN_MAX_FRAME,
                admin: false,
                role_ceiling: Role::ReadWrite,
                limits: LimitSummary::default(),
            };
            let mut out = Vec::new();
            Encoder::new(1 << 20, false)
                .encode(&Message::Control(hello), &mut out)
                .unwrap();
            let _ = b.write_all(&out);
            offered
        });
        let r = Connection::dial(Arc::new(d), hello(), Timing::default());
        let offered = server.join().unwrap();
        assert_eq!(offered, features::OFFERED & crate::FOREIGN_OFFER);
        assert_eq!(offered & features::IMAGES, 0);
        assert!(
            matches!(r, Err(crate::ClientError::Protocol(_))),
            "{:?}",
            r.err()
        );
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
