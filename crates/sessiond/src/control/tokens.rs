//! The daemon's table of control tokens (session-control 6.2): what each
//! token allows, how it is kept in the key store, and how a token shown in
//! `ControlOpen` is found. Nothing here touches a connection or a thread;
//! the actor (`actor/control/tokens.rs`) keeps the order and the worker.
//!
//! The daemon never keeps a token, only the SHA-256 of its 32 bytes. A
//! token shown is hashed and compared with every hash of the table in
//! constant time; the value itself is never compared, stored or printed.
//!
//! The key store holds one entry per token under the service
//! `<APP_ID>.control-tokens`, named by the token's name, and one entry
//! [`INDEX`] with the list of names (the store cannot list its entries).
//! Only names in the list are loaded. Everything read back is treated as
//! possibly damaged: an entry that does not parse, whose name is not the
//! one it is stored under, whose rights hold a bit this build does not
//! know, or whose life is longer than allowed is not loaded, so it is
//! never honoured.

use std::collections::BTreeMap;

use crabitty_session_proto::control::{
    Rights, TOKEN_LIFE_DEFAULT_S, TOKEN_LIFE_MAX_S, TOKENS_MAX, TokenInfo, token_name_ok,
};
use serde::{Deserialize, Serialize};

/// The key-store entry that lists the names of the tokens. It is not a
/// token name: `~` is not allowed in one.
pub const INDEX: &str = "~index";

/// How long a token lives at most, in milliseconds.
pub const LIFE_MAX_MS: u64 = TOKEN_LIFE_MAX_S as u64 * 1000;

/// The key-store service of the table.
#[must_use]
pub fn service() -> String {
    format!("{}.control-tokens", crabitty_brand::APP_ID)
}

/// The hash the daemon keeps of a token.
#[must_use]
pub fn hash(token: &[u8; 32]) -> [u8; 32] {
    crabitty_crypto::sha256(token)
}

/// One token as the daemon knows it: never the token, only its hash.
#[derive(Clone, PartialEq, Eq)]
pub struct Entry {
    /// Its name.
    pub name: String,
    /// SHA-256 of the token.
    pub hash: [u8; 32],
    /// What it allows at most.
    pub rights: Rights,
    /// The one session it opens; `None` for any.
    pub session: Option<String>,
    /// Wall clock when it ends (ms since the Unix epoch).
    pub expires_ms: u64,
    /// Wall clock when it was made.
    pub created_ms: u64,
    /// The process that asked for it.
    pub created_pid: Option<u32>,
    /// The user that asked for it.
    pub created_uid: Option<u32>,
    /// Wall clock of its last use.
    pub last_used_ms: Option<u64>,
    /// How many control attachments were opened with it.
    pub uses: u64,
}

impl std::fmt::Debug for Entry {
    // The hash is not secret the way the token is, but it is the one thing
    // a guess is checked against: it stays out of every print.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Entry")
            .field("name", &self.name)
            .field("rights", &self.rights.names())
            .field("session", &self.session)
            .field("expires_ms", &self.expires_ms)
            .field("uses", &self.uses)
            .finish_non_exhaustive()
    }
}

impl Entry {
    /// What `TokenListed` shows of it.
    #[must_use]
    pub fn info(&self) -> TokenInfo {
        TokenInfo {
            name: self.name.clone(),
            rights: self.rights,
            session: self.session.clone(),
            expires_ms: self.expires_ms,
            created_ms: self.created_ms,
            created_pid: self.created_pid,
            created_uid: self.created_uid,
            last_used_ms: self.last_used_ms,
            uses: self.uses,
        }
    }

    /// Whether it has ended at wall clock `now_ms`.
    #[must_use]
    pub const fn ended(&self, now_ms: u64) -> bool {
        self.expires_ms <= now_ms
    }
}

/// An entry as the key store holds it.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    v: u8,
    name: String,
    sha256: String,
    rights: u8,
    session: Option<String>,
    expires_ms: u64,
    created_ms: u64,
    created_pid: Option<u32>,
    created_uid: Option<u32>,
    last_used_ms: Option<u64>,
    uses: u64,
}

fn hex(b: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(b.len() * 2);
    for x in b {
        let _ = write!(out, "{x:02x}");
    }
    out
}

fn unhex32(s: &str) -> Option<[u8; 32]> {
    let b = s.as_bytes();
    if b.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (o, pair) in out.iter_mut().zip(b.as_chunks::<2>().0) {
        let s = std::str::from_utf8(pair).ok()?;
        *o = u8::from_str_radix(s, 16).ok()?;
    }
    Some(out)
}

/// The key store's bytes of an entry.
#[must_use]
pub fn encode(e: &Entry) -> Vec<u8> {
    serde_json::to_vec(&Stored {
        v: 1,
        name: e.name.clone(),
        sha256: hex(&e.hash),
        rights: e.rights.0,
        session: e.session.clone(),
        expires_ms: e.expires_ms,
        created_ms: e.created_ms,
        created_pid: e.created_pid,
        created_uid: e.created_uid,
        last_used_ms: e.last_used_ms,
        uses: e.uses,
    })
    .unwrap_or_default()
}

/// The entry the key store holds under `name`, when it is whole and
/// within every rule; `None` for anything else.
#[must_use]
pub fn decode(name: &str, bytes: &[u8]) -> Option<Entry> {
    let s: Stored = serde_json::from_slice(bytes).ok()?;
    let rights = Rights(s.rights);
    let ok = s.v == 1
        && s.name == name
        && token_name_ok(&s.name)
        && s.rights & !Rights::KNOWN == 0
        && !rights.is_empty()
        && s.session
            .as_ref()
            .is_none_or(|x| !x.is_empty() && x.len() <= crabitty_session_proto::text::NAME_MAX)
        && s.expires_ms > s.created_ms
        && s.expires_ms - s.created_ms <= LIFE_MAX_MS;
    if !ok {
        return None;
    }
    Some(Entry {
        hash: unhex32(&s.sha256)?,
        name: s.name,
        rights,
        session: s.session,
        expires_ms: s.expires_ms,
        created_ms: s.created_ms,
        created_pid: s.created_pid,
        created_uid: s.created_uid,
        last_used_ms: s.last_used_ms,
        uses: s.uses,
    })
}

/// The key store's bytes of the list of names.
#[must_use]
pub fn encode_index<'a>(names: impl Iterator<Item = &'a str>) -> Vec<u8> {
    serde_json::to_vec(&names.collect::<Vec<_>>()).unwrap_or_default()
}

/// The names in the list the key store holds: valid names only, each
/// once, at most [`TOKENS_MAX`] of them. `None` when the list does not
/// parse at all.
#[must_use]
pub fn decode_index(bytes: &[u8]) -> Option<Vec<String>> {
    let names: Vec<String> = serde_json::from_slice(bytes).ok()?;
    let mut out: Vec<String> = Vec::new();
    for n in names {
        if out.len() == TOKENS_MAX {
            break;
        }
        if token_name_ok(&n) && !out.contains(&n) {
            out.push(n);
        }
    }
    Some(out)
}

/// Why a mint cannot be made as asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MintError {
    /// The name breaks the rule.
    Name,
    /// No known right was asked for.
    Rights,
    /// The life is longer than 90 days.
    Life,
    /// The session name is empty or too long.
    Session,
}

impl MintError {
    /// The sentence for the caller.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::Name => "a token name is 1 to 64 letters, digits, '.', '_' or '-'",
            Self::Rights => "a token has to hold at least one right",
            Self::Life => "a token lives 90 days at most",
            Self::Session => "a session name is 1 to 64 bytes",
        }
    }
}

/// A mint as the daemon will make it: the rights this build knows, and
/// the life in milliseconds (0 asks for the default).
///
/// # Errors
/// [`MintError`] for the first rule broken.
pub fn check_mint(
    name: &str,
    rights: Rights,
    session: Option<&str>,
    life_s: u32,
) -> Result<(Rights, u64), MintError> {
    if !token_name_ok(name) {
        return Err(MintError::Name);
    }
    let rights = rights.and(Rights::ALL);
    if rights.is_empty() {
        return Err(MintError::Rights);
    }
    if session.is_some_and(|s| s.is_empty() || s.len() > crabitty_session_proto::text::NAME_MAX) {
        return Err(MintError::Session);
    }
    let life_s = match life_s {
        0 => TOKEN_LIFE_DEFAULT_S,
        s if s > TOKEN_LIFE_MAX_S => return Err(MintError::Life),
        s => s,
    };
    Ok((rights, u64::from(life_s) * 1000))
}

/// The daemon's tokens, by name. At most [`TOKENS_MAX`].
#[derive(Clone, Debug, Default)]
pub struct Table {
    entries: BTreeMap<String, Entry>,
}

impl Table {
    /// A table of these entries (from the key store): the first
    /// [`TOKENS_MAX`], each name once.
    #[must_use]
    pub fn of(entries: Vec<Entry>) -> Self {
        let mut t = Self::default();
        for e in entries {
            if t.entries.len() < TOKENS_MAX {
                t.entries.entry(e.name.clone()).or_insert(e);
            }
        }
        t
    }

    /// The entry whose hash is the hash of `token` and that has not ended
    /// at `now_ms`. Every hash of the table is compared, in constant time,
    /// whatever matched: how long this takes does not tell which entry, or
    /// how much of a hash, a guess matched.
    #[must_use]
    pub fn find(&self, token: &[u8; 32], now_ms: u64) -> Option<&Entry> {
        let h = hash(token);
        let mut found = None;
        for e in self.entries.values() {
            if crabitty_crypto::ct_eq(&e.hash, &h) && found.is_none() {
                found = Some(e);
            }
        }
        found.filter(|e| !e.ended(now_ms))
    }

    /// The entry named `name`.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&Entry> {
        self.entries.get(name)
    }

    /// The entry named `name`, to change its counters.
    pub fn get_mut(&mut self, name: &str) -> Option<&mut Entry> {
        self.entries.get_mut(name)
    }

    /// How many tokens there are.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// No token.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Adds `e`. `false` (nothing changed) when the name is taken or the
    /// table is full.
    pub fn insert(&mut self, e: Entry) -> bool {
        if self.entries.contains_key(&e.name) || self.entries.len() >= TOKENS_MAX {
            return false;
        }
        self.entries.insert(e.name.clone(), e);
        true
    }

    /// Takes out the entry named `name`.
    pub fn remove(&mut self, name: &str) -> Option<Entry> {
        self.entries.remove(name)
    }

    /// The names, in order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.entries.keys().map(String::as_str)
    }

    /// What `TokenListed` shows: the tokens that have not ended, by name.
    #[must_use]
    pub fn infos(&self, now_ms: u64) -> Vec<TokenInfo> {
        self.entries
            .values()
            .filter(|e| !e.ended(now_ms))
            .map(Entry::info)
            .collect()
    }

    /// Takes out the tokens that ended at `now_ms`.
    pub fn take_ended(&mut self, now_ms: u64) -> Vec<Entry> {
        let ended: Vec<String> = self
            .entries
            .values()
            .filter(|e| e.ended(now_ms))
            .map(|e| e.name.clone())
            .collect();
        ended
            .iter()
            .filter_map(|n| self.entries.remove(n))
            .collect()
    }

    /// When the next token ends.
    #[must_use]
    pub fn next_end(&self) -> Option<u64> {
        self.entries.values().map(|e| e.expires_ms).min()
    }
}

// ------------------------------------------------------------- the worker

/// A job for the worker that keeps the table in the key store. Jobs are
/// done one after the other, in the order they were sent.
#[derive(Debug)]
pub enum Job {
    /// Read the table (once, first).
    Load,
    /// Keep a new token; answered [`Done::Stored`].
    Store {
        /// The actor's number for the request.
        ticket: u64,
        /// The token.
        entry: Entry,
    },
    /// Write the counters of a token that is kept already; nothing is
    /// written when it is no longer listed. Answered [`Done::Touched`]
    /// only when that fails.
    Touch(Entry),
    /// Forget a token; answered [`Done::Removed`].
    Remove {
        /// The actor's number for the request (0: nobody waits for it).
        ticket: u64,
        /// Its name.
        name: String,
    },
}

/// What the worker read at the start.
#[derive(Debug)]
pub struct Loaded {
    /// The tokens that are whole and within every rule.
    pub entries: Vec<Entry>,
    /// Names in the list whose entry was missing or damaged, and is not
    /// honoured.
    pub skipped: usize,
}

/// What the worker finished.
#[derive(Debug)]
pub enum Done {
    /// The table was read, or could not be.
    Loaded(Result<Loaded, String>),
    /// A new token is kept, or is not.
    Stored {
        /// The request.
        ticket: u64,
        /// Why not.
        result: Result<(), String>,
    },
    /// The counters of a token could not be written.
    Touched(String),
    /// A token is no longer listed, or still is.
    Removed {
        /// The request.
        ticket: u64,
        /// Why not.
        result: Result<(), String>,
    },
}

fn store_text(e: &crabitty_crypto::CryptoError) -> String {
    e.to_string()
}

/// Reads the table from `store`.
///
/// # Errors
/// The store could not be read, or its list of names is damaged. Then no
/// token is honoured.
pub fn load(store: &dyn crabitty_crypto::KeyStore) -> Result<(Loaded, Vec<String>), String> {
    let service = service();
    let names = match store.get(&service, INDEX).map_err(|e| store_text(&e))? {
        None => Vec::new(),
        Some(b) => decode_index(&b).ok_or("the list of tokens in the key store is damaged")?,
    };
    let mut entries = Vec::new();
    let mut skipped = 0;
    for n in &names {
        match store.get(&service, n).map_err(|e| store_text(&e))? {
            Some(b) => match decode(n, &b) {
                Some(e) => entries.push(e),
                None => skipped += 1,
            },
            None => skipped += 1,
        }
    }
    Ok((Loaded { entries, skipped }, names))
}

/// Does the jobs of `jobs` against `store` until the sender is gone, and
/// hands each result to `done`. The list of names is the worker's own:
/// it holds every name the store lists, also the ones that were not
/// loaded (a damaged entry, or one a later version wrote), so that none is
/// dropped from the store by accident.
pub fn run_worker(
    store: &dyn crabitty_crypto::KeyStore,
    jobs: &std::sync::mpsc::Receiver<Job>,
    done: &dyn Fn(Done),
) {
    let service = service();
    let mut names: Vec<String> = Vec::new();
    let write_index = |names: &[String]| {
        store
            .put(
                &service,
                INDEX,
                &encode_index(names.iter().map(String::as_str)),
            )
            .map_err(|e| store_text(&e))
    };
    for job in jobs {
        match job {
            Job::Load => {
                let r = load(store);
                done(Done::Loaded(r.map(|(l, n)| {
                    names = n;
                    l
                })));
            }
            Job::Store { ticket, entry } => {
                let mut result = store
                    .put(&service, &entry.name, &encode(&entry))
                    .map_err(|e| store_text(&e));
                if result.is_ok() {
                    let added = !names.contains(&entry.name);
                    if added {
                        names.push(entry.name.clone());
                    }
                    result = write_index(&names);
                    if result.is_err() {
                        if added {
                            names.retain(|n| *n != entry.name);
                        }
                        let _ = store.delete(&service, &entry.name);
                    }
                }
                done(Done::Stored { ticket, result });
            }
            Job::Touch(entry) => {
                if names.contains(&entry.name)
                    && let Err(e) = store.put(&service, &entry.name, &encode(&entry))
                {
                    done(Done::Touched(store_text(&e)));
                }
            }
            Job::Remove { ticket, name } => {
                let before = names.len();
                names.retain(|n| *n != name);
                let result = if names.len() == before {
                    Ok(())
                } else {
                    write_index(&names)
                };
                if result.is_ok() {
                    // The list no longer names it, so it is never loaded
                    // again; the entry itself goes too, if the store lets
                    // it.
                    let _ = store.delete(&service, &name);
                } else {
                    names.push(name);
                }
                done(Done::Removed { ticket, result });
            }
        }
    }
}

#[cfg(test)]
mod tests;
