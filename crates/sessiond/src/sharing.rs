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
//! Root is not listed and is closed here too, but it comes in on the
//! private socket as a guest of its own ([`root_entry`]): every guard below
//! applies to it as to one account.
//!
//! Windows has a shared pipe instead of the shared socket. The table is
//! keyed by the account as the system names it ([`AccountId`]: a uid, or
//! a security identifier), the pipe's access list is built from the
//! table's identifiers and rebuilt with it, and the accept path compares
//! the SID of the client's token (read through impersonation) against the
//! table, at medium integrity or above ([`admit_id`]). An elevated
//! administrator and SYSTEM come in on the private pipe as root does on
//! Linux, under root's key (`#0`, [`crabitty_config::sharing::is_root_id`]).
//!
//! Guests have counters of their own ([`GuestSlots`] for connections in
//! their hello, the actor's for connected ones, [`AcceptRate`] for the
//! accept thread), so they can never use up the owner's.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crabitty_config::sharing::{AccountId, ResolvedAccount, ShareRole, SharedAccount, is_root_id};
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
/// Other accounts' control attachments on one session, all together. They
/// are counted apart from the owner's programs, which never lose a place to
/// them; across the daemon they are bounded by [`GUESTS`].
pub const GUEST_CONTROLS_PER_SESSION: usize = 8;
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

/// The accounts the daemon admits now, and what each may do. Only
/// entries that count ([`crabitty_config::sharing::AccountState::Active`])
/// are here, so a name that does not resolve, a duplicate, the owner's own
/// account, root and an entry whose lookup failed admit nobody.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AdmitTable {
    entries: HashMap<AccountId, AdmitEntry>,
}

/// The entry of root, which comes in on the private socket as a guest of
/// this account (`PeerInfo::root_guest`): read-write, every session. It is
/// in no table, so no change of the list removes it, and no setting keeps
/// root out.
#[must_use]
pub fn root_entry() -> AdmitEntry {
    AdmitEntry {
        user: crabitty_session_transport::ROOT_ACCOUNT.to_owned(),
        role: Role::ReadWrite,
        scope: Scope::All,
    }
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
            let id = r.id.clone().or_else(|| r.uid.map(AccountId::Uid));
            let Some(id) = id.filter(|_| r.state.is_active()) else {
                continue;
            };
            // `resolve_list` marks a second entry of an account a
            // duplicate; the first one wins here as well whatever it was
            // given.
            entries.entry(id).or_insert_with(|| AdmitEntry {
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
        self.entries.get(&AccountId::Uid(uid))
    }

    /// The entry of the account `id`.
    #[must_use]
    pub fn get_id(&self, id: &AccountId) -> Option<&AdmitEntry> {
        self.entries.get(id)
    }

    /// No account is admitted.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Every entry, in no order.
    pub fn entries(&self) -> impl Iterator<Item = &AdmitEntry> {
        self.entries.values()
    }

    /// The admitted uids, in order (the accounts named by a uid).
    #[must_use]
    pub fn uids(&self) -> Vec<u32> {
        let mut v: Vec<u32> = self.entries.keys().filter_map(AccountId::uid).collect();
        v.sort_unstable();
        v
    }

    /// The admitted accounts, in order.
    #[must_use]
    pub fn ids(&self) -> Vec<AccountId> {
        let mut v: Vec<AccountId> = self.entries.keys().cloned().collect();
        v.sort_unstable();
        v
    }

    /// The security identifiers of the admitted accounts, in order: what
    /// the shared pipe's access list admits on Windows.
    #[must_use]
    pub fn sids(&self) -> Vec<String> {
        self.ids()
            .into_iter()
            .filter_map(|id| match id {
                AccountId::Sid(s) => Some(s),
                AccountId::Uid(_) => None,
            })
            .collect()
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
    /// Windows: a token below medium integrity (a sandboxed process).
    LowIntegrity,
    /// Listed: the peer it becomes.
    Guest(PeerInfo),
}

/// Whether the client of the shared pipe whose token names `id` at
/// `integrity` comes in (Windows): the owner's own account, SYSTEM, an
/// account the table does not hold and a token below medium integrity are
/// closed; a listed account becomes a peer from another account, never an
/// admin, with its entry's role and sessions.
#[must_use]
pub fn admit_id(
    id: &AccountId,
    integrity: crabitty_session_transport::Integrity,
    pid: Option<u32>,
    owner: &AccountId,
    table: &AdmitTable,
) -> Admit {
    if id == owner {
        return Admit::Owner;
    }
    if is_root_id(id) {
        return Admit::Root;
    }
    if !crabitty_session_transport::shared_integrity_ok(integrity) {
        return Admit::LowIntegrity;
    }
    match table.get_id(id) {
        None => Admit::Unlisted,
        Some(e) => Admit::Guest(PeerInfo {
            kind: PeerKind::Shared,
            admin: false,
            pid,
            uid: id.uid(),
            bridge_addr: None,
            device: None,
            role_ceiling: e.role,
            scope: e.scope.clone(),
            account: Some(e.user.clone()),
            account_id: Some(id.clone()),
            integrity: Some(integrity),
        }),
    }
}

/// The key under which a guest's connections are counted: its account as
/// the system names it (root, and on Windows an elevated administrator or
/// SYSTEM, under `#0`), else its uid, else one key for every peer without
/// either.
#[must_use]
pub fn guest_key(peer: &PeerInfo) -> AccountId {
    peer.account_id
        .clone()
        .unwrap_or(AccountId::Uid(peer.uid.unwrap_or(u32::MAX)))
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
            account_id: Some(crabitty_session_transport::AccountId::Uid(uid)),
            integrity: None,
        }),
    }
}

// ================================================================ the log

/// The longest `detail` of a sharing record (the access log's own bound).
pub const LOG_DETAIL_MAX: usize = crate::access_log::DETAIL_MAX;
/// How often at most a summary of unlisted connections is written, and a
/// refusal record for one guest's connection.
pub const LOG_EVERY: Duration = Duration::from_secs(60);
/// The uids a summary of unlisted connections names.
pub const UNLISTED_NAMED: usize = 8;
/// The distinct uids counted between two summaries; the connections of
/// further uids are counted without their uid.
pub const UNLISTED_UIDS_MAX: usize = 1024;

fn role_word(r: Role) -> &'static str {
    match r {
        Role::ReadOnly => "read-only",
        Role::ReadWrite => "read-write",
    }
}

/// `words` joined by `sep` after `head`, as many as fit in `max` bytes
/// with room for a closing `+N more`.
fn fit(head: &str, words: &[String], sep: &str, max: usize) -> String {
    let mut out = head.to_owned();
    for (i, w) in words.iter().enumerate() {
        let left = words.len() - i - 1;
        let piece = if i == 0 {
            w.clone()
        } else {
            format!("{sep}{w}")
        };
        // Room for this word and, if more follow, for the tail.
        let tail = if left > 0 {
            format!(", +{left} more").len()
        } else {
            0
        };
        if out.len() + piece.len() + tail > max {
            let rest = words.len() - i;
            out.push_str(&format!("{}+{rest} more", if i == 0 { "" } else { ", " }));
            return out;
        }
        out.push_str(&piece);
    }
    out
}

/// An entry as the log names it: `dana read-write sessions build,deploy`
/// or `dana read-only all`.
#[must_use]
pub fn describe_entry(e: &AdmitEntry) -> String {
    let head = format!("{} {}", e.user, role_word(e.role));
    match &e.scope {
        Scope::All => format!("{head} all"),
        Scope::Sessions(names) => fit(&format!("{head} sessions "), names, ",", LOG_DETAIL_MAX),
    }
}

/// What a change of the list in force says to the log: an account that
/// gained access (`share_allow`) or lost some (`share_deny`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ListChange {
    /// The account gained an entry, a role or sessions: the entry as it
    /// is now.
    Allow {
        /// The entry's account.
        id: AccountId,
        /// [`describe_entry`] of the entry now.
        detail: String,
    },
    /// The account lost its entry, a role or sessions: what changed (the
    /// actor adds how many connections it closed).
    Deny {
        /// The account it had.
        id: AccountId,
        /// What changed.
        what: String,
    },
}

/// Whether every session `b` covers is covered by `a`.
fn covers(a: &Scope, b: &Scope) -> bool {
    match (a, b) {
        (Scope::All, _) => true,
        (Scope::Sessions(_), Scope::All) => false,
        (Scope::Sessions(x), Scope::Sessions(y)) => y.iter().all(|n| x.contains(n)),
    }
}

/// Why the account of `old` (an entry that counted) no longer counts,
/// from the list as resolved now.
fn why_gone(old: &AdmitEntry, old_id: &AccountId, now: &[ResolvedAccount]) -> String {
    use crabitty_config::sharing::AccountState as S;
    let Some(r) = now.iter().find(|r| r.user == old.user) else {
        return format!("{} removed from the list", old.user);
    };
    let id = r.id.clone().or_else(|| r.uid.map(AccountId::Uid));
    match (r.state, id) {
        (S::NoSuchAccount, _) => format!("{} no longer resolves to an account", old.user),
        (S::LookupFailed, _) => format!("{} could not be looked up", old.user),
        (S::Root, _) => format!("{} now resolves to root", old.user),
        (S::OwnAccount, _) => format!("{} now resolves to this account", old.user),
        (S::Duplicate, _) => format!("{} is now named by an earlier entry", old.user),
        (S::NotAPerson, _) => format!("{} is not one person's account", old.user),
        (S::Active, Some(AccountId::Uid(u))) if AccountId::Uid(u) != *old_id => {
            format!("{} now resolves to uid {u}", old.user)
        }
        (S::Active, Some(AccountId::Sid(s))) if AccountId::Sid(s.clone()) != *old_id => {
            format!("{} now resolves to {s}", old.user)
        }
        (S::Active, _) => format!("{} removed from the list", old.user),
    }
}

/// The records a change of the list in force from `old` to `new` gives
/// (`now` is the new list as resolved, for the reason an entry no longer
/// counts), in uid order: a removed account a deny; a new one an allow; a
/// changed one an allow when it gained a role or sessions and a deny when
/// it lost one (both when it did both). A change of the entry's `user`
/// text alone gives nothing.
#[must_use]
pub fn list_changes(
    old: &AdmitTable,
    new: &AdmitTable,
    now: &[ResolvedAccount],
) -> Vec<ListChange> {
    let mut ids = old.ids();
    ids.extend(new.ids());
    ids.sort_unstable();
    ids.dedup();
    let mut out = Vec::new();
    for id in ids {
        match (old.get_id(&id), new.get_id(&id)) {
            (Some(o), None) => out.push(ListChange::Deny {
                what: why_gone(o, &id, now),
                id,
            }),
            (None, Some(n)) => out.push(ListChange::Allow {
                id,
                detail: describe_entry(n),
            }),
            (Some(o), Some(n)) => {
                let raised = o.role == Role::ReadOnly && n.role == Role::ReadWrite;
                let lowered = o.role == Role::ReadWrite && n.role == Role::ReadOnly;
                let widened = !covers(&o.scope, &n.scope);
                let narrowed = !covers(&n.scope, &o.scope);
                if raised || widened {
                    out.push(ListChange::Allow {
                        id: id.clone(),
                        detail: describe_entry(n),
                    });
                }
                if lowered || narrowed {
                    let mut what = Vec::new();
                    if lowered {
                        what.push("role read-write to read-only".to_owned());
                    }
                    if narrowed {
                        let lost: Vec<String> = match (&o.scope, &n.scope) {
                            (Scope::Sessions(x), Scope::Sessions(y)) => {
                                x.iter().filter(|s| !y.contains(s)).cloned().collect()
                            }
                            _ => Vec::new(),
                        };
                        what.push(if lost.is_empty() {
                            "every session to some".to_owned()
                        } else {
                            fit("lost sessions ", &lost, ",", LOG_DETAIL_MAX / 2)
                        });
                    }
                    out.push(ListChange::Deny {
                        id: id.clone(),
                        what: format!("{} {}", n.user, what.join(", ")),
                    });
                }
            }
            (None, None) => {}
        }
    }
    out
}

/// Connections from accounts that are not listed, counted by the accept
/// thread between two summaries; at most [`UNLISTED_UIDS_MAX`] uids are
/// held, so a flood costs a bounded amount of memory however many uids it
/// comes from.
#[derive(Debug, Default)]
pub struct UnlistedTally {
    inner: Mutex<Tally>,
}

#[derive(Debug, Default)]
struct Tally {
    total: u64,
    per: HashMap<u32, u64>,
}

/// One summary of unlisted connections.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnlistedSummary {
    /// Connections.
    pub total: u64,
    /// The most frequent uids (at most [`UNLISTED_NAMED`]), most first,
    /// with their count.
    pub top: Vec<(u32, u64)>,
    /// Further uids counted.
    pub more: usize,
    /// Connections of uids beyond [`UNLISTED_UIDS_MAX`], not by uid.
    pub uncounted: u64,
}

impl UnlistedTally {
    /// Counts one closed connection of `uid`.
    pub fn note(&self, uid: u32) {
        let mut t = lock(&self.inner);
        t.total = t.total.saturating_add(1);
        let len = t.per.len();
        match t.per.get_mut(&uid) {
            Some(n) => *n = n.saturating_add(1),
            None if len < UNLISTED_UIDS_MAX => {
                t.per.insert(uid, 1);
            }
            None => {}
        }
    }

    /// The summary of what was counted since the last one, and a fresh
    /// count; `None` when nothing was.
    #[must_use]
    pub fn take(&self) -> Option<UnlistedSummary> {
        let t = std::mem::take(&mut *lock(&self.inner));
        if t.total == 0 {
            return None;
        }
        let mut all: Vec<(u32, u64)> = t.per.into_iter().collect();
        all.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        let counted: u64 = all.iter().map(|(_, n)| *n).sum();
        let more = all.len().saturating_sub(UNLISTED_NAMED);
        all.truncate(UNLISTED_NAMED);
        Some(UnlistedSummary {
            total: t.total,
            top: all,
            more,
            uncounted: t.total.saturating_sub(counted),
        })
    }
}

impl UnlistedSummary {
    /// The record's detail: `40 connections; uids 1002 x38, 1003 x2, +3
    /// more`, within [`LOG_DETAIL_MAX`] bytes.
    #[must_use]
    pub fn detail(&self) -> String {
        let mut s = format!(
            "{} connection{}; uids ",
            self.total,
            if self.total == 1 { "" } else { "s" }
        );
        // Room kept for the two tails below.
        let room = LOG_DETAIL_MAX - 64;
        let mut shown = 0;
        for (uid, n) in &self.top {
            let sep = if shown == 0 { "" } else { ", " };
            let piece = format!("{sep}{uid} x{n}");
            if s.len() + piece.len() > room {
                break;
            }
            s.push_str(&piece);
            shown += 1;
        }
        let more = self.top.len() - shown + self.more;
        if more > 0 {
            s.push_str(&format!(
                "{}+{more} more",
                if shown == 0 { "" } else { ", " }
            ));
        }
        if self.uncounted > 0 {
            s.push_str(&format!("; {} not by uid", self.uncounted));
        }
        s
    }
}

/// The refusals of one guest connection: written at once the first time,
/// then at most once per [`LOG_EVERY`] with the count since the last
/// record.
#[derive(Clone, Debug, Default)]
pub struct RefusalGate {
    last: Option<Instant>,
    owed: u64,
    what: &'static str,
}

impl RefusalGate {
    /// A refusal of `what` at `now`: `Some((count, what))` when a record
    /// is due now (the count includes this one).
    pub fn note(&mut self, now: Instant, what: &'static str) -> Option<(u64, &'static str)> {
        self.owed = self.owed.saturating_add(1);
        self.what = what;
        self.due(now)
    }

    /// The record owed at `now`, if a minute has passed since the last.
    pub fn due(&mut self, now: Instant) -> Option<(u64, &'static str)> {
        if self.owed == 0 {
            return None;
        }
        if self
            .last
            .is_some_and(|t| now.saturating_duration_since(t) < LOG_EVERY)
        {
            return None;
        }
        self.last = Some(now);
        Some((std::mem::take(&mut self.owed), self.what))
    }

    /// Refusals not yet written.
    #[must_use]
    pub fn owed(&self) -> u64 {
        self.owed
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
    /// What the accept path counted of unlisted accounts since the last
    /// call (the summary record of session-sharing 9.3).
    fn take_unlisted(&self) -> Option<UnlistedSummary> {
        None
    }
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
    per: HashMap<AccountId, usize>,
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
        self.enter_id(AccountId::Uid(uid))
    }

    /// Takes a slot for the account `id` ([`guest_key`]), or `None` when
    /// either limit is reached.
    #[must_use]
    pub fn enter_id(&self, id: AccountId) -> Option<GuestGuard> {
        let mut c = lock(&self.inner);
        let mine = c.per.get(&id).copied().unwrap_or(0);
        if c.total >= self.total || mine >= self.per_uid {
            return None;
        }
        c.total += 1;
        c.per.insert(id.clone(), mine + 1);
        Some(GuestGuard {
            inner: Arc::clone(&self.inner),
            id,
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
    id: AccountId,
}

impl Drop for GuestGuard {
    fn drop(&mut self) {
        let mut c = lock(&self.inner);
        c.total = c.total.saturating_sub(1);
        if let Some(n) = c.per.get_mut(&self.id) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                c.per.remove(&self.id);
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
/// uid; on Windows the system's account lookup, which also says whether a
/// security identifier is one person's account.
#[must_use]
pub fn system_resolver() -> Resolver {
    #[cfg(windows)]
    {
        // The system's account lookup, for this process's account.
        Arc::new(|accounts: &[SharedAccount]| {
            use crabitty_config::sharing::AccountIds as _;
            let own = crabitty_session_transport::share::own_token()
                .map_or_else(|_| AccountId::Sid(String::new()), |t| AccountId::Sid(t.sid));
            let lookup = crabitty_session_transport::share::WindowsAccounts;
            // A group's security identifier has the form of a person's:
            // the system says which it is, and a group's entry is left
            // out (an identifier it cannot look up counts as before).
            crabitty_config::sharing::resolve_list_checked(
                accounts,
                &own,
                &mut |u| lookup.resolve_id(u),
                &mut |id| lookup.is_person(id),
            )
        })
    }
    #[cfg(not(windows))]
    {
        Arc::new(|accounts: &[SharedAccount]| {
            let own = crate::hardening::current_euid().unwrap_or(u32::MAX);
            let lookup = crabitty_config::sharing::Lookup::system();
            crabitty_config::sharing::resolve_list(accounts, own, &mut |u| lookup.resolve(u))
        })
    }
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
#[cfg(any(target_os = "linux", target_os = "macos"))]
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
    /// The same by uid, since the last summary.
    pub tally: Arc<UnlistedTally>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl std::fmt::Debug for Acceptor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Acceptor")
            .field("owner", &self.owner)
            .finish_non_exhaustive()
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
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
                    self.tally.note(cred.uid);
                }
                drop(stream);
                Accepted::Closed(other)
            }
        }
    }
}

/// The shared socket's service (Linux and macOS): makes the socket when the actor
/// asks, runs its accept thread, and removes it again.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub struct ShareService {
    base: std::path::PathBuf,
    acceptor: Acceptor,
    resolver: Resolver,
    running: Mutex<Option<Running>>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct Running {
    path: String,
    stopper: crabitty_session_transport::share::ShareStopper,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl std::fmt::Debug for ShareService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShareService")
            .field("base", &self.base)
            .finish_non_exhaustive()
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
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
                tally: Arc::default(),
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

#[cfg(any(target_os = "linux", target_os = "macos"))]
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

    fn take_unlisted(&self) -> Option<UnlistedSummary> {
        self.acceptor.tally.take()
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

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Drop for ShareService {
    fn drop(&mut self) {
        self.close();
    }
}

/// The accept thread: at most [`ACCEPTS_PER_SEC`] accepts a second; each
/// connection decided by [`Acceptor::handle`]. Ends when stopped; the
/// socket goes with it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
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

// ======================================================= the service (Windows)

/// The accept path of the shared pipe (Windows): the decision on an
/// identified client and the hand-over to the connection layer.
#[cfg(windows)]
#[derive(Clone)]
pub struct PipeAcceptor {
    /// The owner's account (this process's SID).
    pub owner: AccountId,
    /// The table in force.
    pub table: Arc<std::sync::RwLock<Arc<AdmitTable>>>,
    /// The connection layer.
    pub server: Arc<dyn crate::actor::ConnServer>,
    /// Connections closed because their account is not listed.
    pub unlisted: Arc<AtomicU64>,
}

#[cfg(windows)]
impl PipeAcceptor {
    /// Decides on one identified client: only a listed account at medium
    /// integrity or above is handed to the connection layer; everyone else
    /// is closed with nothing more read and nothing written.
    pub fn handle(
        &self,
        h: &crate::actor::ActorHandle,
        guest: crabitty_session_transport::share::PipeGuest,
    ) -> Accepted {
        let table = Arc::clone(&self.table.read().unwrap_or_else(PoisonError::into_inner));
        let id = AccountId::Sid(guest.sid.clone());
        match admit_id(&id, guest.integrity, guest.pid, &self.owner, &table) {
            Admit::Guest(_) if h.stopping() => {
                guest.close();
                Accepted::Stopping
            }
            Admit::Guest(peer) => {
                let conn = h.next_conn_id();
                self.server
                    .serve(conn, guest.into_transport(peer), h.clone());
                Accepted::Served(conn)
            }
            other => {
                if other == Admit::Unlisted {
                    self.unlisted.fetch_add(1, Ordering::Relaxed);
                }
                guest.close();
                Accepted::Closed(other)
            }
        }
    }
}

/// The shared pipe's service (Windows): makes the pipe when the actor asks,
/// runs its accept thread, sets its access list from every new table, and
/// closes it again.
#[cfg(windows)]
pub struct PipeShareService {
    acceptor: PipeAcceptor,
    resolver: Resolver,
    running: Mutex<Option<PipeRunning>>,
}

#[cfg(windows)]
struct PipeRunning {
    path: String,
    stopper: crabitty_session_transport::share::SharedPipeStopper,
    access: crabitty_session_transport::share::GuestAccess,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(windows)]
impl std::fmt::Debug for PipeShareService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PipeShareService")
            .field("owner", &self.acceptor.owner)
            .finish_non_exhaustive()
    }
}

#[cfg(windows)]
impl PipeShareService {
    /// A service for the owner `owner_sid`, the connection layer `server`
    /// and the lookup `resolver`. Nothing is made until the actor asks.
    #[must_use]
    pub fn new(
        owner_sid: String,
        server: Arc<dyn crate::actor::ConnServer>,
        resolver: Resolver,
    ) -> Self {
        Self {
            acceptor: PipeAcceptor {
                owner: AccountId::Sid(owner_sid),
                table: Arc::default(),
                server,
                unlisted: Arc::default(),
            },
            resolver,
            running: Mutex::new(None),
        }
    }

    fn owner_sid(&self) -> &str {
        match &self.acceptor.owner {
            AccountId::Sid(s) => s.as_str(),
            AccountId::Uid(_) => "",
        }
    }

    fn table_sids(&self) -> Vec<String> {
        self.acceptor
            .table
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .sids()
    }
}

#[cfg(windows)]
impl SharePort for PipeShareService {
    fn resolve(&self, accounts: &[SharedAccount]) -> Vec<ResolvedAccount> {
        (self.resolver)(accounts)
    }

    fn set_table(&self, table: Arc<AdmitTable>) {
        let sids = table.sids();
        *self
            .acceptor
            .table
            .write()
            .unwrap_or_else(PoisonError::into_inner) = table;
        // The system's access list follows the table: an account taken off
        // the list can no longer open the pipe at all.
        if let Some(r) = lock(&self.running).as_ref() {
            r.access.set_guests(&sids);
        }
    }

    fn open(&self, h: &crate::actor::ActorHandle) -> Result<String, String> {
        let mut running = lock(&self.running);
        if let Some(r) = running.as_ref() {
            return Ok(r.path.clone());
        }
        let owner = self.owner_sid().to_owned();
        let mut pipe =
            crabitty_session_transport::share::SharedPipe::create(&owner, &self.table_sids())
                .map_err(|e| e.0)?;
        let path = pipe.path().display().to_string();
        let stopper = pipe.stopper();
        let access = pipe.access(&owner);
        let acceptor = self.acceptor.clone();
        let h = h.clone();
        let thread = std::thread::Builder::new()
            .name("sessiond-share-accept".into())
            .spawn(move || {
                let mut rate = AcceptRate::new(ACCEPTS_PER_SEC, ACCEPT_BURST, Instant::now());
                loop {
                    while let Err(wait) = rate.take(Instant::now()) {
                        std::thread::sleep(wait);
                    }
                    match pipe.accept() {
                        Ok(Some(guest)) => {
                            let _ = acceptor.handle(&h, guest);
                        }
                        Ok(None) => return,
                        Err(_) => std::thread::sleep(Duration::from_millis(10)),
                    }
                }
            })
            .map_err(|e| format!("the shared pipe cannot be served: {e}"))?;
        *running = Some(PipeRunning {
            path: path.clone(),
            stopper,
            access,
            thread: Some(thread),
        });
        Ok(path)
    }

    fn close(&self) {
        let taken = lock(&self.running).take();
        if let Some(mut r) = taken {
            r.stopper.stop();
            if let Some(t) = r.thread.take() {
                let _ = t.join();
            }
        }
    }
}

#[cfg(windows)]
impl Drop for PipeShareService {
    fn drop(&mut self) {
        self.close();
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
            id: uid.map(AccountId::Uid),
            role: ShareRole::ReadOnly,
            sessions: None,
            state,
        }
    }

    fn table(list: &[ResolvedAccount]) -> AdmitTable {
        AdmitTable::from_resolved(list)
    }

    fn with(
        user: &str,
        uid: Option<u32>,
        role: ShareRole,
        sessions: Option<&[&str]>,
    ) -> ResolvedAccount {
        ResolvedAccount {
            role,
            sessions: sessions.map(|s| s.iter().map(|n| (*n).to_owned()).collect()),
            ..resolved(
                user,
                uid,
                if uid.is_some() {
                    AccountState::Active
                } else {
                    AccountState::NoSuchAccount
                },
            )
        }
    }

    #[test]
    fn an_entry_is_named_by_account_role_and_sessions() {
        let t = table(&[
            with(
                "dana",
                Some(1001),
                ShareRole::ReadWrite,
                Some(&["build", "deploy"]),
            ),
            with("sam", Some(1002), ShareRole::ReadOnly, None),
        ]);
        assert_eq!(
            describe_entry(t.get(1001).unwrap()),
            "dana read-write sessions build,deploy"
        );
        assert_eq!(describe_entry(t.get(1002).unwrap()), "sam read-only all");
        // Sixty-four long names do not fit: the rest is counted.
        let long: Vec<String> = (0..64)
            .map(|i| format!("{i:02}{}", "x".repeat(62)))
            .collect();
        let refs: Vec<&str> = long.iter().map(String::as_str).collect();
        let t = table(&[with("kim", Some(1003), ShareRole::ReadOnly, Some(&refs))]);
        let d = describe_entry(t.get(1003).unwrap());
        assert!(d.len() <= LOG_DETAIL_MAX, "{d}");
        assert!(d.starts_with("kim read-only sessions 00"), "{d}");
        assert!(d.ends_with(" more"), "{d}");
    }

    #[test]
    fn a_change_of_the_list_gives_allow_and_deny_records() {
        let ro = ShareRole::ReadOnly;
        let rw = ShareRole::ReadWrite;
        let none = AdmitTable::default();
        let one = [with("dana", Some(1001), ro, None)];
        // A new entry; a removed one.
        assert_eq!(
            list_changes(&none, &table(&one), &one),
            [ListChange::Allow {
                id: AccountId::Uid(1001),
                detail: "dana read-only all".into()
            }]
        );
        assert_eq!(
            list_changes(&table(&one), &none, &[]),
            [ListChange::Deny {
                id: AccountId::Uid(1001),
                what: "dana removed from the list".into()
            }]
        );
        // The name no longer resolves; it resolves to another uid.
        let gone = [with("dana", None, ro, None)];
        assert_eq!(
            list_changes(&table(&one), &table(&gone), &gone),
            [ListChange::Deny {
                id: AccountId::Uid(1001),
                what: "dana no longer resolves to an account".into()
            }]
        );
        let moved = [with("dana", Some(1005), ro, None)];
        assert_eq!(
            list_changes(&table(&one), &table(&moved), &moved),
            [
                ListChange::Deny {
                    id: AccountId::Uid(1001),
                    what: "dana now resolves to uid 1005".into()
                },
                ListChange::Allow {
                    id: AccountId::Uid(1005),
                    detail: "dana read-only all".into()
                },
            ]
        );
        // Raised and narrowed at once: both.
        let both = [with("dana", Some(1001), rw, Some(&["build"]))];
        assert_eq!(
            list_changes(&table(&one), &table(&both), &both),
            [
                ListChange::Allow {
                    id: AccountId::Uid(1001),
                    detail: "dana read-write sessions build".into()
                },
                ListChange::Deny {
                    id: AccountId::Uid(1001),
                    what: "dana every session to some".into()
                },
            ]
        );
        // Lowered, and sessions lost.
        let wide = [with("dana", Some(1001), rw, Some(&["build", "deploy"]))];
        let narrow = [with("dana", Some(1001), ro, Some(&["build"]))];
        assert_eq!(
            list_changes(&table(&wide), &table(&narrow), &narrow),
            [ListChange::Deny {
                id: AccountId::Uid(1001),
                what: "dana role read-write to read-only, lost sessions deploy".into()
            }]
        );
        // Widened: an allow with the entry as it is now.
        assert_eq!(
            list_changes(&table(&narrow), &table(&wide), &wide),
            [ListChange::Allow {
                id: AccountId::Uid(1001),
                detail: "dana read-write sessions build,deploy".into()
            }]
        );
        // The same access under another text of the name: nothing.
        let renamed = [with("#1001", Some(1001), ro, None)];
        assert!(list_changes(&table(&one), &table(&renamed), &renamed).is_empty());
        assert!(list_changes(&table(&one), &table(&one), &one).is_empty());
    }

    #[test]
    fn a_thousand_unlisted_connections_make_one_bounded_summary() {
        let t = UnlistedTally::default();
        assert_eq!(t.take(), None, "nothing counted, nothing written");
        for i in 0..1000u32 {
            let uid = match i {
                0..600 => 1002,
                600..900 => 1003,
                _ => 1010 + i % 10,
            };
            t.note(uid);
        }
        let s = t.take().unwrap();
        assert_eq!(s.total, 1000);
        assert_eq!(s.top.len(), UNLISTED_NAMED);
        assert_eq!((s.top[0], s.top[1]), ((1002, 600), (1003, 300)));
        assert_eq!(s.more, 4);
        assert_eq!(
            s.detail(),
            "1000 connections; uids 1002 x600, 1003 x300, 1010 x10, 1011 x10, 1012 x10, \
             1013 x10, 1014 x10, 1015 x10, +4 more"
        );
        assert_eq!(t.take(), None, "counted afresh after a summary");

        // However many uids and connections: memory and the line are bounded.
        for uid in 0..(UNLISTED_UIDS_MAX as u32 + 500) {
            t.note(u32::MAX - uid);
            t.note(u32::MAX - uid);
        }
        let s = t.take().unwrap();
        assert_eq!(s.more + s.top.len(), UNLISTED_UIDS_MAX);
        assert_eq!(s.uncounted, 1000);
        let d = s.detail();
        assert!(d.len() <= LOG_DETAIL_MAX, "{} bytes: {d}", d.len());
        assert!(d.ends_with("; 1000 not by uid"), "{d}");
        let big = UnlistedSummary {
            total: u64::MAX,
            top: vec![(u32::MAX, u64::MAX); UNLISTED_NAMED],
            more: usize::MAX / 2,
            uncounted: u64::MAX,
        };
        assert!(big.detail().len() <= LOG_DETAIL_MAX, "{}", big.detail());
        let one = UnlistedSummary {
            total: 1,
            top: vec![(1002, 1)],
            more: 0,
            uncounted: 0,
        };
        assert_eq!(one.detail(), "1 connection; uids 1002 x1");
    }

    #[test]
    fn a_connections_refusals_are_written_at_most_once_a_minute() {
        let t0 = Instant::now();
        let s = |n| t0 + Duration::from_secs(n);
        let mut g = RefusalGate::default();
        assert_eq!(g.due(t0), None, "nothing owed");
        assert_eq!(g.note(t0, "x"), Some((1, "x")), "the first at once");
        for _ in 0..49 {
            assert_eq!(g.note(s(1), "y"), None);
        }
        assert_eq!(g.owed(), 49);
        assert_eq!(g.due(s(59)), None);
        assert_eq!(g.due(s(60)), Some((49, "y")), "a minute later, the count");
        assert_eq!(g.note(s(61), "z"), None);
        assert_eq!(g.due(s(119)), None);
        assert_eq!(g.due(s(120)), Some((1, "z")));
        assert_eq!(g.due(s(500)), None);
        assert_eq!(g.note(s(500), "w"), Some((1, "w")));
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

    /// Broken, this shows a client of the shared pipe let in that is the
    /// owner, SYSTEM, unlisted or sandboxed, or a listed one made an admin
    /// or given more than its entry.
    #[test]
    fn the_shared_pipe_admits_by_the_tokens_sid_alone() {
        use crabitty_session_transport::Integrity;
        let sid = |n: u32| AccountId::Sid(format!("S-1-5-21-9-{n}"));
        let mut dana = resolved("dana", None, AccountState::Active);
        dana.id = Some(sid(1002));
        dana.role = ShareRole::ReadWrite;
        dana.sessions = Some(vec!["build".into()]);
        let t = AdmitTable::from_resolved(&[dana]);
        assert_eq!(t.sids(), vec!["S-1-5-21-9-1002".to_owned()]);
        assert!(t.uids().is_empty());
        let owner = sid(1001);
        let m = Integrity::Medium;
        assert_eq!(admit_id(&owner, m, None, &owner, &t), Admit::Owner);
        let system = AccountId::Sid("S-1-5-18".into());
        assert_eq!(
            admit_id(&system, Integrity::System, None, &owner, &t),
            Admit::Root
        );
        assert_eq!(admit_id(&sid(1003), m, None, &owner, &t), Admit::Unlisted);
        assert_eq!(
            admit_id(&sid(1002), Integrity::Low, None, &owner, &t),
            Admit::LowIntegrity
        );
        let Admit::Guest(p) = admit_id(&sid(1002), Integrity::High, Some(9), &owner, &t) else {
            panic!("listed");
        };
        assert_eq!(p.kind, PeerKind::Shared);
        assert!(!p.admin);
        assert_eq!(p.uid, None);
        assert_eq!(p.account_id, Some(sid(1002)));
        assert_eq!(p.integrity, Some(Integrity::High));
        assert_eq!(p.role_ceiling, Role::ReadWrite);
        assert_eq!(p.scope, Scope::Sessions(vec!["build".into()]));
        assert_eq!(guest_key(&p), sid(1002));
        // A uid entry is not a SID's, and the other way round.
        assert!(t.get(1002).is_none());
        let root = PeerInfo::root_guest_named(None, "SYSTEM".into());
        assert_eq!(guest_key(&root), AccountId::Uid(0));
        // The pending slots count each account apart.
        let slots = GuestSlots::new(8, 1);
        let _a = slots.enter_id(sid(1002)).unwrap();
        assert!(slots.enter_id(sid(1002)).is_none());
        assert!(slots.enter_id(sid(1003)).is_some());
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

    /// Broken, the owner's command would get no digest of the list in
    /// force, so `access allow` would answer before the daemon had taken a
    /// changed role (a run on macOS showed a guest's next connection still
    /// read-only); or the digest would not follow the list as the daemon
    /// applied it; or a command of an older build would be sent a kind it
    /// cannot read.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_status_carries_the_digest_of_the_list_in_force() {
        use crabitty_config::sharing::list_digest;
        use crabitty_session_proto::features;
        use crabitty_session_proto::msg::{ClientKind, ControlMsg};

        use crate::testing::{TestConn, TestDaemon, TestOptions};

        struct Port;
        impl SharePort for Port {
            fn resolve(&self, accounts: &[SharedAccount]) -> Vec<ResolvedAccount> {
                crabitty_config::sharing::resolve_list(accounts, u32::MAX - 1, &mut |_| Ok(None))
            }
            fn set_table(&self, _table: Arc<AdmitTable>) {}
            fn open(&self, _h: &crate::actor::ActorHandle) -> Result<String, String> {
                Ok("/fake/s".into())
            }
            fn close(&self) {}
        }
        let td = TestDaemon::start_with(TestOptions {
            scripted: true,
            ports: crate::actor::Ports {
                share: Some(Arc::new(Port) as Arc<dyn SharePort>),
                ..crate::actor::Ports::default()
            },
            ..TestOptions::default()
        })
        .unwrap();
        let owner = td.connect();
        let older = td.connect_as(
            ClientKind::Ctl,
            features::OFFERED & !features::SHARE_APPLIED,
            Role::ReadWrite,
        );
        let status = |c: &TestConn| {
            c.send(ControlMsg::SharingStatusRequest);
            c.expect("a sharing status", |m| {
                matches!(
                    m,
                    ControlMsg::SharingStatus { .. }
                        | ControlMsg::SharingStatus2 { .. }
                        | ControlMsg::SharingStatus3 { .. }
                )
            })
        };
        let entry = |role: ShareRole| SharedAccount {
            user: "dana".into(),
            role,
            sessions: Some(vec!["build".into()]),
        };
        let roles = [ShareRole::ReadOnly, ShareRole::ReadWrite];
        for (n, role) in roles.into_iter().enumerate() {
            let list = vec![entry(role)];
            td.handle().post(crate::msg::ActorMsg::Sharing(ListUpdate {
                seq: next_seq(),
                refresh: false,
                accounts: list.clone(),
                resolved: vec![ResolvedAccount {
                    user: "dana".into(),
                    uid: Some(61_501),
                    id: Some(AccountId::Uid(61_501)),
                    role,
                    sessions: list[0].sessions.clone(),
                    state: AccountState::Active,
                }],
            }));
            owner.send(ControlMsg::Ping {
                nonce: 90 + n as u64,
            });
            owner.expect("Pong", |m| matches!(m, ControlMsg::Pong { .. }));
            match status(&owner) {
                ControlMsg::SharingStatus3 {
                    applied, accounts, ..
                } => {
                    assert_eq!(applied, Some(list_digest(&list)), "{role:?}");
                    assert_eq!(accounts.len(), 1);
                }
                other => panic!("the answer to a command with every bit: {other:?}"),
            }
        }
        // A command without the bit gets the answer it can read.
        assert!(matches!(status(&older), ControlMsg::SharingStatus2 { .. }));
    }
}
