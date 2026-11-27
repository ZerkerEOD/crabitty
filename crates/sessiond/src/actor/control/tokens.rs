//! Control tokens in the actor (session-control 6.2): making, listing and
//! revoking them, opening a control attachment with one, and their end.
//!
//! The table lives in the key store and is read once, by a worker thread
//! of its own, the first time a request needs it (so that a daemon whose
//! programs use no token never touches the key store, and a locked
//! keyring is not asked at every start); the requests that need it wait
//! until it was read. The actor keeps a copy and sends the worker every
//! change, in order. The actor never waits for the key store. Until
//! the table was read no token is honoured; when it cannot be read, or a
//! later write to it fails, no token is honoured again until the daemon
//! restarts (the control attachments already open stay, and end with their
//! token).
//!
//! A token's value exists in the daemon only between the moment it is made
//! and the moment `TokenMinted` is handed to the connection that asked
//! (while the key store takes the hash); it is wiped when it goes. It is
//! never logged, never in an error text and never in a debug print.
//!
//! Who may make, list or revoke: an admin peer with a read-write ceiling,
//! with no read-only attachment on the connection, that is not a control
//! connection and not a peer from another account. Nobody else is asked,
//! whatever rights the token holds.

use std::collections::{BTreeMap, HashMap};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use crabitty_crypto::zeroize::Zeroizing;
use crabitty_session_proto::command::Refusal;
use crabitty_session_proto::control::{Rights, TOKENS_MAX};
use crabitty_session_proto::features;
use crabitty_session_proto::msg::{ByeReason, ClientKind, ControlMsg, ErrorAbout, ErrorCode, Role};
use crabitty_session_proto::token::TokenValue;
use crabitty_session_transport::PeerKind;

use super::super::{Actor, now_ms};
use crate::control::tokens::{self as pure, Done, Entry, Job, Table};
use crate::msg::{AccessAction, AccessRecord, ActorMsg, ConnId, ControlAccess};

const NOT_ALLOWED: &str =
    "only the owner, or an admin device that may write, can make, list or revoke tokens";
const NOT_READY: &str = "the tokens are still being read from the key store; try again in a moment";
const NO_STORE: &str = "tokens cannot be checked: the daemon's key store is not available";
const NOT_VALID: &str = "this token is not valid: it is unknown, has ended or was revoked";
const ONE_AT_A_TIME: &str = "another token request of this connection is not answered yet";
const REVOKED: &str = "the token this program opened with was revoked";
const ENDED: &str = "the token this program opened with has ended";

/// Where the table stands.
#[derive(Debug, Default)]
enum State {
    /// Nothing needed it yet.
    #[default]
    Idle,
    /// The worker reads it.
    Loading,
    /// Read; every write since was taken.
    Ready,
    /// It could not be read, or a write failed: no token is honoured and
    /// none is made. `loaded`: the copy in memory was read before.
    Broken { why: String, loaded: bool },
}

/// A mint that is not answered yet: waiting for the key store to take it.
struct Mint {
    conn: ConnId,
    name: String,
    rights: Rights,
    session: Option<String>,
    expires_ms: u64,
    /// Who asks, as the log keeps it.
    kind: ClientKind,
    peer: PeerKind,
    pid: Option<u32>,
    uid: Option<u32>,
    bridge_addr: Option<String>,
    /// The token and what the key store is given, once made.
    made: Option<(Zeroizing<[u8; 32]>, Entry)>,
}

/// The actor's tokens.
#[derive(Default)]
pub(super) struct Tokens {
    state: State,
    table: Table,
    jobs: Option<Sender<Job>>,
    next: u64,
    mints: BTreeMap<u64, Mint>,
    /// Revokes the key store has not finished: who waits for the answer.
    revokes: BTreeMap<u64, ConnId>,
    /// The token request each connection waits for (one at a time, so
    /// that the answers come in the order of the requests).
    busy: HashMap<ConnId, u64>,
    /// Requests that wait until the table was read, in the order they came.
    parked: Vec<(ConnId, ControlMsg)>,
}

/// Requests that may wait for the table to be read; one more is answered
/// at once (and finds the table not ready).
const PARKED_MAX: usize = 64;

impl Tokens {
    fn ticket(&mut self) -> u64 {
        self.next = self.next.wrapping_add(1).max(1);
        self.next
    }

    /// The copy in memory may be used to decide anything.
    const fn usable(&self) -> bool {
        matches!(self.state, State::Ready)
    }

    /// The copy in memory was read (and may be listed).
    const fn loaded(&self) -> bool {
        matches!(
            self.state,
            State::Ready | State::Broken { loaded: true, .. }
        )
    }

    fn broken(&mut self, why: String) {
        let loaded = self.loaded();
        self.state = State::Broken { why, loaded };
    }

    fn send(&mut self, job: Job) -> bool {
        let sent = self.jobs.as_ref().is_some_and(|j| j.send(job).is_ok());
        if !sent {
            self.jobs = None;
            self.broken("the key store's worker stopped".into());
        }
        sent
    }
}

impl Actor {
    // ------------------------------------------------------------ start

    /// `c` when it may be handled now; `None` when it waits for the table
    /// to be read (it is handled once it was). Only an open with a token
    /// and the token requests wait; the first of them starts the reading.
    pub(in crate::actor) fn tokens_park(
        &mut self,
        conn: ConnId,
        c: ControlMsg,
    ) -> Option<ControlMsg> {
        let needs = matches!(
            c,
            ControlMsg::ControlOpen { token: Some(_), .. }
                | ControlMsg::TokenMint { .. }
                | ControlMsg::TokenList
                | ControlMsg::TokenRevoke { .. }
        );
        // Another account's connection uses no token: its open is refused
        // without the table being read for it.
        if !needs || self.is_guest(conn) {
            return Some(c);
        }
        if matches!(self.ctl.tokens.state, State::Idle) {
            self.tokens_start();
        }
        if !matches!(self.ctl.tokens.state, State::Loading)
            || self.ctl.tokens.parked.len() >= PARKED_MAX
        {
            return Some(c);
        }
        self.ctl.tokens.parked.push((conn, c));
        None
    }

    /// The table was read, or could not be: the requests that waited for
    /// it are handled now, in their order.
    fn tokens_unpark(&mut self) {
        for (conn, c) in std::mem::take(&mut self.ctl.tokens.parked) {
            if self.h.port(conn).is_some() {
                self.control(conn, c);
            }
        }
    }

    /// Starts the worker of the table and has it read the table.
    fn tokens_start(&mut self) {
        let Some(store) = self.ports.key_store.clone() else {
            self.ctl.tokens.state = State::Broken {
                why: "this daemon has no key store".into(),
                loaded: false,
            };
            return;
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let h = self.h.clone();
        let spawned = std::thread::Builder::new()
            .name("sessiond-tokens".into())
            .spawn(move || {
                pure::run_worker(store.as_ref(), &rx, &|d| {
                    h.post(ActorMsg::TokenStore(d));
                });
            });
        if spawned.is_err() {
            self.ctl.tokens.state = State::Broken {
                why: "no thread for the key store".into(),
                loaded: false,
            };
            return;
        }
        self.ctl.tokens.jobs = Some(tx);
        self.ctl.tokens.state = State::Loading;
        self.ctl.tokens.send(Job::Load);
    }

    /// The worker finished a job.
    pub(in crate::actor) fn token_store_done(&mut self, d: Done) {
        let name = crabitty_brand::SESSION_BINARY_NAME;
        match d {
            Done::Loaded(Ok(l)) => {
                if l.skipped > 0 {
                    eprintln!(
                        "{name}: {} control tokens in the key store are damaged and are not honoured",
                        l.skipped
                    );
                }
                self.ctl.tokens.table = Table::of(l.entries);
                if matches!(self.ctl.tokens.state, State::Loading) {
                    self.ctl.tokens.state = State::Ready;
                }
                self.tokens_due();
                self.tokens_unpark();
            }
            Done::Loaded(Err(why)) => {
                eprintln!("{name}: control tokens are not available: {why}");
                self.ctl.tokens.state = State::Broken { why, loaded: false };
                self.tokens_unpark();
            }
            Done::Stored { ticket, result } => self.mint_stored(ticket, result),
            Done::Touched(why) => {
                eprintln!("{name}: the key store did not take a control token's counters: {why}");
                self.ctl.tokens.broken(why);
            }
            Done::Removed { ticket, result } => {
                if let Err(why) = &result {
                    eprintln!("{name}: the key store could not remove a control token: {why}");
                    self.ctl.tokens.broken(why.clone());
                }
                let Some(conn) = self.ctl.tokens.revokes.remove(&ticket) else {
                    return;
                };
                if self.ctl.tokens.busy.get(&conn) != Some(&ticket) {
                    return;
                }
                self.ctl.tokens.busy.remove(&conn);
                match result {
                    Ok(()) => {
                        self.send(conn, ControlMsg::Done);
                    }
                    Err(why) => self.error(
                        conn,
                        ErrorCode::Failed,
                        &format!(
                            "the token is revoked until the daemon restarts, but the key store could not remove it: {why}"
                        ),
                        ErrorAbout::Request,
                    ),
                }
            }
        }
    }

    // ------------------------------------------------------------- open

    /// The token shown in a `ControlOpen`: its name, its rights and the
    /// one session it opens. The reason in plain words when it opens
    /// nothing.
    pub(super) fn token_for_open(
        &self,
        token: &[u8; 32],
    ) -> Result<(String, Rights, Option<String>), &'static str> {
        match self.ctl.tokens.state {
            State::Ready => {}
            State::Idle | State::Loading => return Err(NOT_READY),
            State::Broken { .. } => return Err(NO_STORE),
        }
        let e = self
            .ctl
            .tokens
            .table
            .find(token, now_ms())
            .ok_or(NOT_VALID)?;
        Ok((e.name.clone(), e.rights, e.session.clone()))
    }

    /// A control attachment opened with token `name`: it is counted, and
    /// the counters are written.
    pub(super) fn token_used(&mut self, name: &str) {
        let now = now_ms();
        let Some(e) = self.ctl.tokens.table.get_mut(name) else {
            return;
        };
        e.uses = e.uses.saturating_add(1);
        e.last_used_ms = Some(now);
        let e = e.clone();
        self.ctl.tokens.send(Job::Touch(e));
    }

    /// Whether the token control attachment `id` opened with has ended by
    /// the wall clock (the timers may not have run yet).
    pub(super) fn token_lapsed(&self, id: u64) -> bool {
        let now = now_ms();
        self.ctl
            .open
            .get(&id)
            .and_then(|a| a.token.as_deref())
            .is_some_and(|name| self.ctl.tokens.table.get(name).is_none_or(|e| e.ended(now)))
    }

    // ---------------------------------------------------------- who asks

    /// Whether `conn` may make, list and revoke tokens (the rule for
    /// secrets, remote-sessions 18.3).
    fn token_admin(&self, conn: ConnId) -> bool {
        self.conn_info(conn).is_some_and(|i| {
            i.peer.admin
                && i.peer.kind != PeerKind::Shared
                && i.peer.role_ceiling == Role::ReadWrite
                && i.features & features::CONTROL != 0
        }) && self.attachment_role(conn) != Some(Role::ReadOnly)
            && !self.on_control_side(conn)
            && !self.is_guest(conn)
    }

    /// The checks every token request starts with; `false`: answered.
    fn token_request_ok(&self, conn: ConnId) -> bool {
        if !self.cfg.control.enabled {
            self.error(
                conn,
                ErrorCode::Forbidden,
                super::CONTROL_OFF,
                ErrorAbout::Request,
            );
            return false;
        }
        if !self.token_admin(conn) {
            self.error(conn, ErrorCode::Forbidden, NOT_ALLOWED, ErrorAbout::Request);
            return false;
        }
        if self.ctl.tokens.busy.contains_key(&conn) {
            self.error(conn, ErrorCode::Limit, ONE_AT_A_TIME, ErrorAbout::Request);
            return false;
        }
        true
    }

    // ------------------------------------------------------------- list

    /// `TokenList`.
    pub(in crate::actor) fn token_list(&mut self, conn: ConnId) {
        if !self.token_request_ok(conn) {
            return;
        }
        if !self.ctl.tokens.loaded() {
            let m = match &self.ctl.tokens.state {
                State::Loading => NOT_READY,
                _ => NO_STORE,
            };
            self.error(conn, ErrorCode::Failed, m, ErrorAbout::Request);
            return;
        }
        let tokens = self.ctl.tokens.table.infos(now_ms());
        self.send(conn, ControlMsg::TokenListed { tokens });
    }

    // ----------------------------------------------------------- revoke

    /// `TokenRevoke`: the token is out of the table at once, and every
    /// control attachment opened with it closes; `Done` follows once the
    /// key store no longer lists it.
    pub(in crate::actor) fn token_revoke(&mut self, conn: ConnId, name: &str) {
        if !self.token_request_ok(conn) {
            return;
        }
        let Some(e) = self.ctl.tokens.table.remove(name) else {
            self.error(
                conn,
                ErrorCode::NotFound,
                "no token has this name",
                ErrorAbout::Request,
            );
            return;
        };
        self.token_close_uses(&e.name, REVOKED);
        self.access_more(
            Some(conn),
            AccessAction::TokenRevoke,
            None,
            None,
            Some(Box::new(token_access(&e.name, e.rights))),
        );
        let ticket = self.ctl.tokens.ticket();
        if self.ctl.tokens.send(Job::Remove {
            ticket,
            name: e.name,
        }) {
            self.ctl.tokens.busy.insert(conn, ticket);
            self.ctl.tokens.revokes.insert(ticket, conn);
        } else {
            self.error(
                conn,
                ErrorCode::Failed,
                "the token is revoked until the daemon restarts, but the key store could not remove it",
                ErrorAbout::Request,
            );
        }
    }

    /// Closes every control attachment opened with token `name`, with
    /// `why` for their calls. Writes that wait for a person or for the log
    /// are refused with them.
    fn token_close_uses(&mut self, name: &str, why: &'static str) -> usize {
        let ids: Vec<u64> = self
            .ctl
            .open
            .values()
            .filter(|a| a.token.as_deref() == Some(name))
            .map(|a| a.id)
            .collect();
        for id in &ids {
            self.control_close(*id, Some((ByeReason::Kicked, Refusal::Forbidden, why)));
        }
        ids.len()
    }

    // -------------------------------------------------------------- end

    /// The tokens that ended: out of the table and the key store, and
    /// their control attachments closed.
    pub(super) fn tokens_due(&mut self) {
        let now = now_ms();
        if self.ctl.tokens.table.next_end().is_none_or(|e| e > now) {
            return;
        }
        for e in self.ctl.tokens.table.take_ended(now) {
            let closed = self.token_close_uses(&e.name, ENDED);
            self.control_log(AccessRecord {
                time_ms: now,
                action: AccessAction::TokenExpired,
                session: None,
                client_kind: None,
                role: None,
                transport: PeerKind::Local,
                pid: None,
                uid: None,
                bridge_addr: None,
                detail: Some(format!("{closed} control attachments closed")),
                control: Some(Box::new(token_access(&e.name, e.rights))),
            });
            self.ctl.tokens.send(Job::Remove {
                ticket: 0,
                name: e.name,
            });
        }
    }

    /// When the next token ends, as a time of the actor's clock.
    pub(super) fn tokens_deadline(&self) -> Option<Instant> {
        let end = self.ctl.tokens.table.next_end()?;
        Some(Instant::now() + Duration::from_millis(end.saturating_sub(now_ms())))
    }

    // ------------------------------------------------------------- mint

    /// `TokenMint`.
    pub(in crate::actor) fn token_mint(
        &mut self,
        conn: ConnId,
        name: String,
        rights: Rights,
        session: Option<String>,
        life_s: u32,
    ) {
        if !self.token_request_ok(conn) {
            return;
        }
        let refuse = |a: &Self, code, m: &str| a.error(conn, code, m, ErrorAbout::Request);
        let (rights, life_ms) = match pure::check_mint(&name, rights, session.as_deref(), life_s) {
            Ok(v) => v,
            Err(e) => return refuse(self, ErrorCode::Invalid, e.message()),
        };
        if !self.ctl.tokens.usable() {
            let m = match &self.ctl.tokens.state {
                State::Idle | State::Loading => NOT_READY.to_owned(),
                State::Broken { why, .. } => format!("no token can be made now: {why}"),
                State::Ready => String::new(),
            };
            return refuse(self, ErrorCode::Failed, &m);
        }
        let taken = self.ctl.tokens.table.get(&name).is_some()
            || self.ctl.tokens.mints.values().any(|m| m.name == name);
        if taken {
            return refuse(
                self,
                ErrorCode::Exists,
                "a token with this name exists already",
            );
        }
        if self.ctl.tokens.table.len() + self.ctl.tokens.mints.len() >= TOKENS_MAX {
            return refuse(
                self,
                ErrorCode::Limit,
                "there are 64 tokens already; revoke one first",
            );
        }
        let Some(info) = self.conn_info(conn) else {
            return;
        };
        let mint = Mint {
            conn,
            name,
            rights,
            session,
            expires_ms: now_ms().saturating_add(life_ms),
            kind: info.kind,
            peer: info.peer.kind,
            pid: info.peer.pid,
            uid: info.peer.uid,
            bridge_addr: info.peer.bridge_addr.clone(),
            made: None,
        };
        let ticket = self.ctl.tokens.ticket();
        self.ctl.tokens.busy.insert(conn, ticket);
        self.ctl.tokens.mints.insert(ticket, mint);
        self.mint_make(ticket);
    }

    /// Makes the token of mint `ticket` and hands its hash to the key
    /// store; the token goes to the caller once the store took it.
    fn mint_make(&mut self, ticket: u64) {
        let now = now_ms();
        let Some(m) = self.ctl.tokens.mints.get(&ticket) else {
            return;
        };
        if m.expires_ms <= now {
            return self.mint_refused(
                ticket,
                ErrorCode::Invalid,
                "the token would have ended before it was made",
                Refusal::Invalid.name(),
            );
        }
        if !self.ctl.tokens.usable() {
            return self.mint_refused(
                ticket,
                ErrorCode::Failed,
                "no token can be made now: the key store is not available",
                Refusal::Failed.name(),
            );
        }
        let Ok(value) = crabitty_crypto::random::<32>() else {
            return self.mint_refused(
                ticket,
                ErrorCode::Failed,
                "the system gave no random bytes for a token",
                Refusal::Failed.name(),
            );
        };
        let value = Zeroizing::new(value);
        let entry = Entry {
            name: m.name.clone(),
            hash: pure::hash(&value),
            rights: m.rights,
            session: m.session.clone(),
            expires_ms: m.expires_ms,
            created_ms: now,
            created_pid: m.pid,
            created_uid: m.uid,
            last_used_ms: None,
            uses: 0,
        };
        if let Some(m) = self.ctl.tokens.mints.get_mut(&ticket) {
            m.made = Some((value, entry.clone()));
        }
        if !self.ctl.tokens.send(Job::Store { ticket, entry }) {
            self.mint_refused(
                ticket,
                ErrorCode::Failed,
                "no token can be made now: the key store is not available",
                Refusal::Failed.name(),
            );
        }
    }

    /// The key store took mint `ticket`, or did not.
    fn mint_stored(&mut self, ticket: u64, result: Result<(), String>) {
        let Some(m) = self.ctl.tokens.mints.remove(&ticket) else {
            return;
        };
        let asked = self.ctl.tokens.busy.get(&m.conn) == Some(&ticket);
        if asked {
            self.ctl.tokens.busy.remove(&m.conn);
        }
        let Some((value, entry)) = m.made.as_ref() else {
            return;
        };
        if let Err(why) = result {
            eprintln!(
                "{}: the key store did not take a control token: {why}",
                crabitty_brand::SESSION_BINARY_NAME
            );
            self.ctl.tokens.broken(why.clone());
            self.mint_log(&m, Some(Refusal::Failed.name()));
            if asked {
                self.error(
                    m.conn,
                    ErrorCode::Failed,
                    &format!("the key store did not take the token: {why}"),
                    ErrorAbout::Request,
                );
            }
            return;
        }
        // The caller went away before it could be given the token: nobody
        // holds it, so it is not kept.
        if !asked || !self.ctl.tokens.table.insert(entry.clone()) {
            self.ctl.tokens.send(Job::Remove {
                ticket: 0,
                name: m.name.clone(),
            });
            self.mint_log(&m, Some(Refusal::Cancelled.name()));
            if asked {
                self.error(
                    m.conn,
                    ErrorCode::Failed,
                    "the token could not be kept; nothing was made",
                    ErrorAbout::Request,
                );
            }
            return;
        }
        self.mint_log(&m, None);
        self.send(
            m.conn,
            ControlMsg::TokenMinted {
                name: m.name.clone(),
                token: TokenValue::from_bytes(**value),
                expires_ms: entry.expires_ms,
            },
        );
    }

    /// Ends mint `ticket` without a token: the caller is told why (when
    /// it is still there and waits), and the log says it.
    fn mint_refused(&mut self, ticket: u64, code: ErrorCode, message: &str, detail: &str) {
        let Some(m) = self.ctl.tokens.mints.remove(&ticket) else {
            return;
        };
        self.mint_log(&m, Some(detail));
        if self.ctl.tokens.busy.get(&m.conn) == Some(&ticket) {
            self.ctl.tokens.busy.remove(&m.conn);
            self.error(m.conn, code, message, ErrorAbout::Request);
        }
    }

    /// A `token_mint` record: made (no detail) or refused (the refusal's
    /// name), with who asked.
    fn mint_log(&self, m: &Mint, detail: Option<&str>) {
        self.control_log(AccessRecord {
            time_ms: now_ms(),
            action: AccessAction::TokenMint,
            session: None,
            client_kind: Some(m.kind),
            role: None,
            transport: m.peer,
            pid: m.pid,
            uid: m.uid,
            bridge_addr: m.bridge_addr.clone(),
            detail: detail.map(str::to_owned),
            control: Some(Box::new(token_access(&m.name, m.rights))),
        });
    }

    /// A connection went away: a mint the key store has is not kept once
    /// it is taken (`mint_stored` finds nobody waiting for it).
    pub(super) fn tokens_conn_closed(&mut self, conn: ConnId) {
        self.ctl.tokens.busy.remove(&conn);
    }
}

/// What a record about token `name` says of it.
fn token_access(name: &str, rights: Rights) -> ControlAccess {
    ControlAccess {
        token: Some(name.to_owned()),
        rights: Some(rights.names()),
        ..ControlAccess::default()
    }
}
