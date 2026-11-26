//! Sharing sessions with other accounts of the same machine: the daemon's
//! side of the shared socket.
//!
//! The owner lists accounts in the configuration (`sharing.accounts`). The
//! list is resolved to uids away from the actor (at start, on every
//! applied reload, every five minutes) and reaches it as a [`ListUpdate`];
//! the actor turns the entries that count into an [`AdmitTable`], hands it
//! to the [`SharePort`] and, in the same turn, closes every connection the
//! new table no longer covers in full.
//!
//! The accept path compares numbers only: the peer's uid from the kernel
//! against the table ([`admit`]). The owner's own uid and uid 0 are closed
//! (the owner has the private socket; root is never listed), so is a uid
//! the table does not hold, with nothing written and no thread started. A
//! listed uid becomes a peer of kind [`PeerKind::Shared`], never an admin,
//! with its entry's role as its ceiling and its entry's sessions as its
//! scope, and goes the normal way of every connection, where the guest
//! lists of [`crate::conn`] and the actor's second check apply.
//!
//! Guests have counters of their own ([`GuestSlots`] for connections in
//! their hello, the actor's for connected ones, [`AcceptRate`] for the
//! accept thread), so they can never use up the owner's.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crabitty_config::sharing::{ResolvedAccount, ShareRole, SharedAccount};
use crabitty_session_proto::msg::Role;
use crabitty_session_transport::{PeerInfo, PeerKind, Scope};

/// Connections of other accounts waiting for their hello, all together.
pub const GUEST_PENDING: usize = 8;
/// Connections of one uid waiting for their hello.
pub const GUEST_PENDING_PER_UID: usize = 2;
/// Connections of one account past their hello.
pub const GUEST_PER_ACCOUNT: usize = 4;
/// Connections of other accounts past their hello, all together.
pub const GUESTS: usize = 16;
/// Other accounts' clients attached to one session.
pub const GUESTS_PER_SESSION: usize = 8;
/// Accepts on the shared socket per second, and the burst above it.
pub const ACCEPTS_PER_SEC: u32 = 20;
/// See [`ACCEPTS_PER_SEC`].
pub const ACCEPT_BURST: u32 = 40;
/// How often the names of the list are looked up again.
pub const LOOKUP_EVERY: Duration = Duration::from_secs(5 * 60);
/// How soon a socket that could not be made is tried again while the
/// list admits someone.
pub const RETRY_EVERY: Duration = Duration::from_secs(10);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

// ================================================================ the table

/// What an entry that counts gives its account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdmitEntry {
    /// The entry's `user` text.
    pub user: String,
    /// The highest role.
    pub role: Role,
    /// The sessions: [`Scope::All`] for an entry without names.
    pub scope: Scope,
}

/// The uids the daemon admits now, and what each may do. Only entries
/// that count ([`crabitty_config::sharing::AccountState::Active`]) are
/// here, so a name that does not resolve, a duplicate, the owner's own
/// account, root and an entry whose lookup failed admit nobody.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AdmitTable {
    entries: HashMap<u32, AdmitEntry>,
}

/// The wire role of a list role.
#[must_use]
pub fn role_of(r: ShareRole) -> Role {
    match r {
        ShareRole::ReadOnly => Role::ReadOnly,
        ShareRole::ReadWrite => Role::ReadWrite,
    }
}

impl AdmitTable {
    /// The table of a resolved list.
    #[must_use]
    pub fn from_resolved(list: &[ResolvedAccount]) -> Self {
        let mut entries = HashMap::new();
        for r in list {
            let Some(uid) = r.uid.filter(|_| r.state.is_active()) else {
                continue;
            };
            // `resolve_list` marks a second entry of a uid a duplicate;
            // the first one wins here as well whatever it was given.
            entries.entry(uid).or_insert_with(|| AdmitEntry {
                user: r.user.clone(),
                role: role_of(r.role),
                scope: match &r.sessions {
                    None => Scope::All,
                    Some(names) => Scope::Sessions(names.clone()),
                },
            });
        }
        Self { entries }
    }

    /// The entry of `uid`.
    #[must_use]
    pub fn get(&self, uid: u32) -> Option<&AdmitEntry> {
        self.entries.get(&uid)
    }

    /// No account is admitted.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The admitted uids, in order.
    #[must_use]
    pub fn uids(&self) -> Vec<u32> {
        let mut v: Vec<u32> = self.entries.keys().copied().collect();
        v.sort_unstable();
        v
    }
}

/// The decision on a connection to the shared socket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Admit {
    /// The owner's own uid: the owner uses the private socket.
    Owner,
    /// Uid 0: never on the list.
    Root,
    /// Not in the table.
    Unlisted,
    /// Listed: the peer it becomes.
    Guest(PeerInfo),
}

/// Whether the peer `uid` comes in, from numbers only.
#[must_use]
pub fn admit(uid: u32, pid: Option<u32>, owner: u32, table: &AdmitTable) -> Admit {
    if uid == owner {
        return Admit::Owner;
    }
    if uid == 0 {
        return Admit::Root;
    }
    match table.get(uid) {
        None => Admit::Unlisted,
        Some(e) => Admit::Guest(PeerInfo {
            kind: PeerKind::Shared,
            admin: false,
            pid,
            uid: Some(uid),
            bridge_addr: None,
            device: None,
            role_ceiling: e.role,
            scope: e.scope.clone(),
            account: Some(e.user.clone()),
        }),
    }
}

// ================================================================ updates

static SEQ: AtomicU64 = AtomicU64::new(1);

/// A number that orders the configuration snapshots the list came from:
/// take it when the configuration was read.
pub fn next_seq() -> u64 {
    SEQ.fetch_add(1, Ordering::Relaxed)
}

/// The list as configured and as resolved, for the actor
/// (`ActorMsg::Sharing`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListUpdate {
    /// [`next_seq`] when the configuration was read. An update older than
    /// one already applied is dropped.
    pub seq: u64,
    /// A lookup of the names again ([`LOOKUP_EVERY`]), not a change of the
    /// configuration: applied only while `accounts` is still the list in
    /// force.
    pub refresh: bool,
    /// The list as the configuration has it.
    pub accounts: Vec<SharedAccount>,
    /// The same list, resolved.
    pub resolved: Vec<ResolvedAccount>,
}

/// What the actor needs of the shared socket's service.
pub trait SharePort: Send + Sync {
    /// Resolves a list (the names are looked up; may take seconds: never
    /// called on the actor's thread).
    fn resolve(&self, accounts: &[SharedAccount]) -> Vec<ResolvedAccount>;
    /// The table the accept path decides by from now on.
    fn set_table(&self, table: Arc<AdmitTable>);
    /// Makes the socket if there is none (every step of its creation) and
    /// starts accepting; the socket's path, or why it could not be made.
    fn open(&self, h: &crate::actor::ActorHandle) -> Result<String, String>;
    /// Stops accepting and removes the socket and its folder.
    fn close(&self);
}

/// Resolves `accounts` and posts the result to the actor, on a thread of
/// its own (a lookup can take seconds). A thread that cannot start is
/// logged; the next lookup comes with the next reload or refresh.
pub fn post_lookup(
    port: &Arc<dyn SharePort>,
    h: &crate::actor::ActorHandle,
    seq: u64,
    refresh: bool,
    accounts: Vec<SharedAccount>,
) {
    let port = Arc::clone(port);
    let h = h.clone();
    let spawned = std::thread::Builder::new()
        .name("sessiond-share-lookup".into())
        .spawn(move || {
            let resolved = port.resolve(&accounts);
            h.post(crate::msg::ActorMsg::Sharing(ListUpdate {
                seq,
                refresh,
                accounts,
                resolved,
            }));
        });
    if let Err(e) = spawned {
        eprintln!(
            "{}: the sharing list cannot be looked up now: {e}",
            crabitty_brand::SESSION_BINARY_NAME
        );
    }
}

/// The sharing list on its way from the configuration's watcher to the
/// actor.
///
/// A reload can come while the daemon still starts, when there is no actor
/// to post to. Its list is kept here, and the start's first lookup
/// ([`ShareWatch::started`]) takes it in place of the list the daemon was
/// started with: a change made in that moment (an account removed, say)
/// is not lost until the next one.
#[derive(Clone)]
pub struct ShareWatch {
    port: Arc<dyn SharePort>,
    waiting: Arc<Mutex<Option<WaitingList>>>,
}

/// The newest list no one has posted yet, with its [`next_seq`].
type WaitingList = (u64, Vec<SharedAccount>);

impl ShareWatch {
    /// For the service `port`.
    #[must_use]
    pub fn new(port: Arc<dyn SharePort>) -> Self {
        Self {
            port,
            waiting: Arc::new(Mutex::new(None)),
        }
    }

    /// An applied reload brought `accounts` (the watcher's thread). With
    /// an actor to reach, the list is resolved here (a lookup may take
    /// seconds) and posted; without one it waits for
    /// [`ShareWatch::started`].
    pub fn reloaded(
        &self,
        actor: &std::sync::OnceLock<crate::actor::ActorHandle>,
        accounts: Vec<SharedAccount>,
    ) {
        // Kept first and only then looked for the actor, so that a start
        // that finishes in between finds the list: one of the two posts
        // it, whoever takes it.
        *lock(&self.waiting) = Some((next_seq(), accounts));
        let Some(h) = actor.get() else { return };
        let Some((seq, accounts)) = lock(&self.waiting).take() else {
            return;
        };
        let resolved = self.port.resolve(&accounts);
        h.post(crate::msg::ActorMsg::Sharing(ListUpdate {
            seq,
            refresh: false,
            accounts,
            resolved,
        }));
    }

    /// The first lookup of a daemon whose actor now runs and can be
    /// reached by the watcher: the list of a reload that came while it
    /// started, else `accounts`, the list it was started with, read at
    /// `seq`.
    pub fn started(&self, h: &crate::actor::ActorHandle, seq: u64, accounts: Vec<SharedAccount>) {
        let (seq, accounts) = lock(&self.waiting).take().unwrap_or((seq, accounts));
        post_lookup(&self.port, h, seq, false, accounts);
    }
}

// ================================================================ limits

/// Slots for other accounts' connections in their hello: [`GUEST_PENDING`]
/// in all, [`GUEST_PENDING_PER_UID`] per uid. Apart from the daemon's own
/// pending slots, so a guest never takes one of the owner's.
#[derive(Clone, Debug)]
pub struct GuestSlots {
    inner: Arc<Mutex<GuestCount>>,
    total: usize,
    per_uid: usize,
}

#[derive(Debug, Default)]
struct GuestCount {
    total: usize,
    per: HashMap<u32, usize>,
}

impl Default for GuestSlots {
    fn default() -> Self {
        Self::new(GUEST_PENDING, GUEST_PENDING_PER_UID)
    }
}

impl GuestSlots {
    /// At most `total` in all and `per_uid` for one uid.
    #[must_use]
    pub fn new(total: usize, per_uid: usize) -> Self {
        Self {
            inner: Arc::default(),
            total,
            per_uid,
        }
    }

    /// Takes a slot for `uid`, or `None` when either limit is reached.
    #[must_use]
    pub fn enter(&self, uid: u32) -> Option<GuestGuard> {
        let mut c = lock(&self.inner);
        let mine = c.per.get(&uid).copied().unwrap_or(0);
        if c.total >= self.total || mine >= self.per_uid {
            return None;
        }
        c.total += 1;
        c.per.insert(uid, mine + 1);
        Some(GuestGuard {
            inner: Arc::clone(&self.inner),
            uid,
        })
    }

    /// Slots in use.
    #[must_use]
    pub fn used(&self) -> usize {
        lock(&self.inner).total
    }
}

/// A taken [`GuestSlots`] slot, given back when dropped.
#[derive(Debug)]
pub struct GuestGuard {
    inner: Arc<Mutex<GuestCount>>,
    uid: u32,
}

impl Drop for GuestGuard {
    fn drop(&mut self) {
        let mut c = lock(&self.inner);
        c.total = c.total.saturating_sub(1);
        if let Some(n) = c.per.get_mut(&self.uid) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                c.per.remove(&self.uid);
            }
        }
    }
}

/// A token bucket for the accept thread: [`ACCEPTS_PER_SEC`] a second,
/// [`ACCEPT_BURST`] at once. Above it the thread waits, the kernel's
/// backlog fills and further connects fail at the caller.
#[derive(Debug)]
pub struct AcceptRate {
    per_sec: u32,
    burst: u32,
    tokens: f64,
    at: Instant,
}

impl AcceptRate {
    /// A full bucket.
    #[must_use]
    pub fn new(per_sec: u32, burst: u32, now: Instant) -> Self {
        Self {
            per_sec,
            burst,
            tokens: f64::from(burst),
            at: now,
        }
    }

    /// Takes a token at `now`; `Err(wait)` when there is none yet.
    pub fn take(&mut self, now: Instant) -> Result<(), Duration> {
        let elapsed = now.saturating_duration_since(self.at).as_secs_f64();
        self.at = now;
        self.tokens = (self.tokens + elapsed * f64::from(self.per_sec)).min(f64::from(self.burst));
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            Ok(())
        } else {
            let missing = 1.0 - self.tokens;
            Err(Duration::from_secs_f64(missing / f64::from(self.per_sec)))
        }
    }
}

// ================================================================ the service

/// How a list is resolved (the system's lookup in the daemon).
pub type Resolver = Arc<dyn Fn(&[SharedAccount]) -> Vec<ResolvedAccount> + Send + Sync>;

/// The system's lookup: `/etc/passwd`, then `getent`, for this process's
/// uid.
#[must_use]
pub fn system_resolver() -> Resolver {
    Arc::new(|accounts: &[SharedAccount]| {
        let own = crate::hardening::current_euid().unwrap_or(u32::MAX);
        let lookup = crabitty_config::sharing::Lookup::system();
        crabitty_config::sharing::resolve_list(accounts, own, &mut |u| lookup.resolve(u))
    })
}

/// What happened to one connection of the shared socket
/// ([`Acceptor::handle`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Accepted {
    /// The peer's credentials could not be read: closed.
    NoCredentials,
    /// Closed unread for this reason (never a guest).
    Closed(Admit),
    /// The daemon is stopping: closed.
    Stopping,
    /// Handed to the connection layer as this connection.
    Served(crate::msg::ConnId),
}

/// The accept path after `accept`: the decision and the hand-over to the
/// connection layer. Apart from the socket, so that a test can give it any
/// peer uid.
#[cfg(target_os = "linux")]
#[derive(Clone)]
pub struct Acceptor {
    /// The owner's uid.
    pub owner: u32,
    /// The table in force.
    pub table: Arc<std::sync::RwLock<Arc<AdmitTable>>>,
    /// The connection layer.
    pub server: Arc<dyn crate::actor::ConnServer>,
    /// Connections closed because their uid is not listed, since start.
    pub unlisted: Arc<AtomicU64>,
}

#[cfg(target_os = "linux")]
impl std::fmt::Debug for Acceptor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Acceptor")
            .field("owner", &self.owner)
            .finish_non_exhaustive()
    }
}

#[cfg(target_os = "linux")]
impl Acceptor {
    /// Decides on one accepted connection, before any byte is read: the
    /// credentials, the owner, root, the table. Only a listed uid costs
    /// more than a close: it is handed to the connection layer as a peer
    /// from another account. Nothing is ever written here.
    pub fn handle(
        &self,
        h: &crate::actor::ActorHandle,
        stream: std::os::unix::net::UnixStream,
        cred: std::io::Result<crabitty_session_transport::share::PeerCred>,
    ) -> Accepted {
        let Ok(cred) = cred else {
            drop(stream);
            return Accepted::NoCredentials;
        };
        let table = Arc::clone(&self.table.read().unwrap_or_else(PoisonError::into_inner));
        match admit(cred.uid, cred.pid, self.owner, &table) {
            Admit::Guest(_) if h.stopping() => {
                drop(stream);
                Accepted::Stopping
            }
            Admit::Guest(peer) => {
                let id = h.next_conn_id();
                let t = crabitty_session_transport::share::guest_transport(stream, peer);
                self.server.serve(id, t, h.clone());
                Accepted::Served(id)
            }
            other => {
                if other == Admit::Unlisted {
                    self.unlisted.fetch_add(1, Ordering::Relaxed);
                }
                drop(stream);
                Accepted::Closed(other)
            }
        }
    }
}

/// The shared socket's service (Linux): makes the socket when the actor
/// asks, runs its accept thread, and removes it again.
#[cfg(target_os = "linux")]
pub struct ShareService {
    base: std::path::PathBuf,
    acceptor: Acceptor,
    resolver: Resolver,
    running: Mutex<Option<Running>>,
}

#[cfg(target_os = "linux")]
struct Running {
    path: String,
    stopper: crabitty_session_transport::share::ShareStopper,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(target_os = "linux")]
impl std::fmt::Debug for ShareService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShareService")
            .field("base", &self.base)
            .finish_non_exhaustive()
    }
}

#[cfg(target_os = "linux")]
impl ShareService {
    /// A service for the owner `owner` with its socket under `base`, the
    /// connection layer `server` and the lookup `resolver`. Nothing is made
    /// until the actor asks.
    #[must_use]
    pub fn new(
        base: std::path::PathBuf,
        owner: u32,
        server: Arc<dyn crate::actor::ConnServer>,
        resolver: Resolver,
    ) -> Self {
        Self {
            base,
            acceptor: Acceptor {
                owner,
                table: Arc::default(),
                server,
                unlisted: Arc::default(),
            },
            resolver,
            running: Mutex::new(None),
        }
    }

    /// The accept path, for tests that give it a peer uid of their own.
    #[must_use]
    pub fn acceptor(&self) -> &Acceptor {
        &self.acceptor
    }

    /// The socket's path while it is open.
    #[must_use]
    pub fn path(&self) -> Option<String> {
        lock(&self.running).as_ref().map(|r| r.path.clone())
    }
}

#[cfg(target_os = "linux")]
impl SharePort for ShareService {
    fn resolve(&self, accounts: &[SharedAccount]) -> Vec<ResolvedAccount> {
        (self.resolver)(accounts)
    }

    fn set_table(&self, table: Arc<AdmitTable>) {
        *self
            .acceptor
            .table
            .write()
            .unwrap_or_else(PoisonError::into_inner) = table;
    }

    fn open(&self, h: &crate::actor::ActorHandle) -> Result<String, String> {
        let mut running = lock(&self.running);
        if let Some(r) = running.as_ref() {
            return Ok(r.path.clone());
        }
        let socket = crabitty_session_transport::share::SharedSocket::create(
            &self.base,
            self.acceptor.owner,
        )
        .map_err(|e| e.0)?;
        let path = socket.path().display().to_string();
        let stopper = socket.stopper();
        let acceptor = self.acceptor.clone();
        let h = h.clone();
        // The socket moves into the thread; if the thread cannot start it
        // is dropped here, which removes it again.
        let thread = std::thread::Builder::new()
            .name("sessiond-share-accept".into())
            .spawn(move || accept_loop(&socket, &acceptor, &h))
            .map_err(|e| format!("the shared socket cannot be served: {e}"))?;
        *running = Some(Running {
            path: path.clone(),
            stopper,
            thread: Some(thread),
        });
        Ok(path)
    }

    fn close(&self) {
        let taken = lock(&self.running).take();
        if let Some(mut r) = taken {
            r.stopper.stop();
            // The thread owns the socket: when it ends, the socket and its
            // folder are removed.
            if let Some(t) = r.thread.take() {
                let _ = t.join();
            }
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for ShareService {
    fn drop(&mut self) {
        self.close();
    }
}

/// The accept thread: at most [`ACCEPTS_PER_SEC`] accepts a second; each
/// connection decided by [`Acceptor::handle`]. Ends when stopped; the
/// socket goes with it.
#[cfg(target_os = "linux")]
fn accept_loop(
    socket: &crabitty_session_transport::share::SharedSocket,
    acceptor: &Acceptor,
    h: &crate::actor::ActorHandle,
) {
    let mut rate = AcceptRate::new(ACCEPTS_PER_SEC, ACCEPT_BURST, Instant::now());
    loop {
        while let Err(wait) = rate.take(Instant::now()) {
            std::thread::sleep(wait);
        }
        match socket.accept() {
            Ok(Some((stream, cred))) => {
                let _ = acceptor.handle(h, stream, cred);
            }
            Ok(None) => return,
            Err(_) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

// ================================================================ tests

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_config::sharing::AccountState;

    fn resolved(user: &str, uid: Option<u32>, state: AccountState) -> ResolvedAccount {
        ResolvedAccount {
            user: user.into(),
            uid,
            role: ShareRole::ReadOnly,
            sessions: None,
            state,
        }
    }

    #[test]
    fn admit_decides_by_the_number_alone() {
        let mut dana = resolved("dana", Some(1001), AccountState::Active);
        dana.role = ShareRole::ReadWrite;
        dana.sessions = Some(vec!["build".into()]);
        let list = vec![
            dana,
            resolved("sam", Some(1002), AccountState::Active),
            // A second entry of 1001 is a duplicate and gives nothing.
            resolved("#1001", Some(1001), AccountState::Duplicate),
            resolved("kim", None, AccountState::NoSuchAccount),
            resolved("lee", None, AccountState::LookupFailed),
            resolved("me", Some(1000), AccountState::OwnAccount),
            resolved("boss", Some(0), AccountState::Root),
        ];
        let t = AdmitTable::from_resolved(&list);
        assert_eq!(t.uids(), vec![1001, 1002]);
        assert_eq!(admit(1000, Some(7), 1000, &t), Admit::Owner);
        assert_eq!(admit(0, Some(7), 1000, &t), Admit::Root);
        assert_eq!(admit(1003, Some(7), 1000, &t), Admit::Unlisted);
        let Admit::Guest(p) = admit(1001, Some(7), 1000, &t) else {
            panic!("1001 is listed");
        };
        assert_eq!(p.kind, PeerKind::Shared);
        assert!(!p.admin);
        assert_eq!(p.uid, Some(1001));
        assert_eq!(p.pid, Some(7));
        assert_eq!(p.role_ceiling, Role::ReadWrite);
        assert_eq!(p.scope, Scope::Sessions(vec!["build".into()]));
        assert_eq!(p.account.as_deref(), Some("dana"));
        let Admit::Guest(p) = admit(1002, None, 1000, &t) else {
            panic!("1002 is listed");
        };
        assert_eq!((p.role_ceiling, p.scope), (Role::ReadOnly, Scope::All));
        // Even a table that held the owner or root would not let them in.
        let odd = AdmitTable::from_resolved(&[
            resolved("x", Some(1000), AccountState::Active),
            resolved("y", Some(0), AccountState::Active),
        ]);
        assert_eq!(admit(1000, None, 1000, &odd), Admit::Owner);
        assert_eq!(admit(0, None, 1000, &odd), Admit::Root);
        assert!(AdmitTable::default().is_empty());
    }

    #[test]
    fn guest_slots_hold_at_their_edges() {
        let s = GuestSlots::new(3, 2);
        let a1 = s.enter(1).unwrap();
        let a2 = s.enter(1).unwrap();
        assert!(s.enter(1).is_none(), "two per uid");
        let b1 = s.enter(2).unwrap();
        assert!(s.enter(3).is_none(), "three in all");
        assert_eq!(s.used(), 3);
        drop(a1);
        assert!(s.enter(1).is_some(), "a slot given back is free again");
        drop((a2, b1));
        assert_eq!(s.used(), 0);
        let d = GuestSlots::default();
        let held: Vec<_> = (0..4u32).flat_map(|u| [d.enter(u), d.enter(u)]).collect();
        assert!(held.iter().all(Option::is_some));
        assert!(d.enter(9).is_none(), "{GUEST_PENDING} in all");
    }

    #[test]
    fn the_accept_rate_allows_its_burst_then_its_rate() {
        let t0 = Instant::now();
        let mut r = AcceptRate::new(ACCEPTS_PER_SEC, ACCEPT_BURST, t0);
        for _ in 0..ACCEPT_BURST {
            assert!(r.take(t0).is_ok());
        }
        let wait = r.take(t0).unwrap_err();
        assert!(wait <= Duration::from_millis(50) && wait > Duration::ZERO);
        // One second later: twenty more, not twenty-one.
        let t1 = t0 + Duration::from_secs(1);
        for _ in 0..ACCEPTS_PER_SEC {
            assert!(r.take(t1).is_ok());
        }
        assert!(r.take(t1).is_err());
    }
}
