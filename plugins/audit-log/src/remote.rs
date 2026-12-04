//! Reading logs (plugins spec 29.5): this instance's own log through the
//! reader thread, the background session service of this machine and
//! hosts by SSH alias through the `audit` channel ([`crate::proto`]), all
//! behind one [`QueryApi`] for the history view.
//!
//! Every call returns at once: an answer known already, or
//! [`Got::Loading`] after the question was sent; [`QueryApi::pump`] (on
//! the timer and on channel events) reports when something arrived, so
//! the view asks again. Answers are kept in memory only (at most
//! [`MAX_CACHE`] bytes, oldest dropped) and dropped by [`QueryApi::close`];
//! nothing fetched reaches the disk but a host's key pin.
//!
//! Everything a server sends is untrusted: answers are decoded with every
//! field bounded ([`crate::proto::decode_reply`]), remote text is cleaned
//! of control and bidirectional characters, remote row ids stay in their
//! source's namespace, and a host's details are built from the proof's
//! first line, checked against the host's pinned key.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crabitty_plugin_rpc::api::WitError;
use crabitty_plugin_rpc::remote::{ChannelEvent, CloseReason};
use crabitty_plugin_rpc::value::{Bytes, Value};

use crate::chain;
use crate::proto::{self, Code, HelloInfo, Reply, Request, WireDetails};
use crate::query::{
    self, At, Filter, Hits, OutPage, PaneSummary, ProofState, QueryError, Row, Timeline,
    VerifySummary,
};
use crate::reader::{Answer, Ask, Reader, Ticket};
use crate::record;
use crate::service::Host;
use crate::store;

/// The plugin that serves the channel (this plugin, in the service).
pub const PLUGIN_ID: &str = "io.zerkersec.audit-log";
/// The folder of the key pins, in the data folder.
pub const REMOTES: &str = "remotes";
/// Memory for answers of every source.
pub const MAX_CACHE: usize = 32 << 20;
/// Searches whose pages can be asked again.
pub const MAX_SEARCHES: usize = 128;
/// Hosts.
pub const MAX_HOSTS: usize = 16;
/// Questions waiting per source.
pub const MAX_WAITING: usize = 32;
/// Longest SSH alias.
pub const MAX_ALIAS: usize = 255;

/// The source id of this instance's own log.
pub const LOCAL: &str = "local";
/// The source id of the background session service.
pub const SERVICE: &str = "service";
/// The note of a search whose cursor was forgotten.
pub const NOTE_RESTARTED: &str = "This list was started again from the newest entries.";
/// What the record list says when the background session service is older
/// than the window and cannot list its records.
pub const SERVICE_TOO_OLD: &str = "The background session service is older than this window and cannot list its records. Its commands are in the History tab.";
/// What a host's log holds (the view says it where it lists a host).
pub const HOST_NOTE: &str = concat!(
    "This holds only what ran in sessions of the session service on that machine, ",
    "not what ran in its other terminals."
);

/// An answer, or that it is on its way.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Got<T> {
    /// Here it is.
    Ready(T),
    /// Asked; [`QueryApi::pump`] says when to ask again.
    Loading,
}

/// How a source is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceState {
    /// Connecting.
    Connecting,
    /// Answering.
    Ready,
    /// The background session service does not run: nothing to read,
    /// not an error.
    NotRunning,
    /// The host's audit key differs from the one pinned; reading goes on,
    /// and its details do not verify until the new key is accepted.
    KeyChanged(String),
    /// It cannot be read (one sentence).
    Failed(String),
}

/// A source as the view lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceInfo {
    /// `local`, `service`, or `host:<alias>`.
    pub id: String,
    /// As people name it.
    pub title: String,
    /// How it is.
    pub state: SourceState,
    /// The machine it names (cleaned).
    pub machine: Option<String>,
    /// What its log holds, when that needs saying.
    pub note: Option<&'static str>,
}

/// How a source's part of a search page stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PartState {
    /// Its rows are in.
    Done,
    /// Still loading.
    Loading,
    /// It cannot be read.
    Failed(String),
}

/// One page of a search over several sources.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SearchPage {
    /// Newest first: (source id, row).
    pub rows: Vec<(String, Row)>,
    /// Ask with this for the next page.
    pub next: Option<String>,
    /// Per source.
    pub parts: Vec<(String, PartState)>,
    /// Some source is still loading: ask again with the same cursor.
    pub pending: bool,
    /// Notes (removed entries, a forgotten cursor).
    pub note: Option<String>,
}

/// How a record's proof checks out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Linked to a record signed by the expected key.
    Verified,
    /// No signed record after it yet.
    NotSignedYet,
    /// It does not check out.
    Failed(String),
}

/// A record's details as the view shows them.
#[derive(Clone, Debug, PartialEq)]
pub struct DetailsView {
    /// The row (from the proof's first line).
    pub row: Row,
    /// Labelled fields.
    pub fields: Vec<(String, crabitty_plugin_rpc::views::FieldValue)>,
    /// Its sequence number.
    pub seq: u64,
    /// The proof's verdict.
    pub verdict: Verdict,
    /// The verdict in words.
    pub verdict_text: String,
}

// ------------------------------------------------------------ the pin

/// The pin file of a host: hex of the SHA-256 of the alias, so no alias
/// can make a path separator or a dot-only name.
pub fn pin_name(alias: &str) -> String {
    format!("{}.pin", chain::hex(&chain::hash(alias.as_bytes())))
}

fn read_pin(data: &Path, alias: &str) -> Option<[u8; 32]> {
    let t = std::fs::read_to_string(data.join(REMOTES).join(pin_name(alias))).ok()?;
    chain::unhex::<32>(t.trim())
}

fn write_pin(data: &Path, alias: &str, key: &[u8; 32]) -> std::io::Result<()> {
    let dir = data.join(REMOTES);
    store::private_dir(&dir)?;
    let path = dir.join(pin_name(alias));
    let tmp = dir.join(format!("{}.tmp", pin_name(alias)));
    {
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.mode(0o600);
        }
        let mut f = o.open(&tmp)?;
        f.write_all(format!("{}\n", chain::hex(key)).as_bytes())?;
        f.sync_data()?;
    }
    std::fs::rename(&tmp, &path)?;
    store::tighten(&path)
}

/// Whether an alias may be given to `channels3.open-host` (the host
/// checks it again).
pub fn alias_ok(a: &str) -> bool {
    !a.is_empty()
        && a.len() <= MAX_ALIAS
        && !a.starts_with('-')
        && a.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'@' | b':'))
}

// ----------------------------------------------------------- the proof

/// Checks a proof: the first line is a record, every line links to the one
/// before it (hash and sequence number), and the last line, when signed,
/// carries `key` and a valid signature by it.
pub fn check_proof(lines: &[String], state: &ProofState, key: Option<&[u8; 32]>) -> Verdict {
    let fail = |w: &str| Verdict::Failed(w.to_owned());
    let mut prev: Option<(u64, chain::Hash)> = None;
    let mut last = None;
    for (i, l) in lines.iter().enumerate() {
        let Ok(r) = record::parse_line(l.as_bytes()) else {
            return fail(if i == 0 {
                "the record is not readable"
            } else {
                "a line of the proof is not readable"
            });
        };
        if let Some((seq, h)) = prev
            && (r.prev != h || r.seq != seq + 1)
        {
            return fail("the lines after the record do not link to it");
        }
        prev = Some((r.seq, chain::hash(l.as_bytes())));
        last = Some(r);
    }
    let Some(last) = last else {
        return fail("the proof is empty");
    };
    let signed = record::is_signed(&last.kind) && last.str("sig").is_some();
    match state {
        ProofState::NotSignedYet if !signed => return Verdict::NotSignedYet,
        ProofState::TooLong => return fail("the proof is longer than one answer can carry"),
        ProofState::Signed(_) if !signed => return fail("the proof does not end with a signature"),
        _ => {}
    }
    if !signed {
        return Verdict::NotSignedYet;
    }
    let Some(key) = key else {
        return fail("no audit key is known for it");
    };
    if last.str("key") != Some(chain::hex(key).as_str()) {
        return fail("it is signed by another key");
    }
    let Some(sig) = last.str("sig").and_then(chain::unhex::<64>) else {
        return fail("the signature is not readable");
    };
    let line = lines.last().map_or(&[][..], |l| l.as_bytes());
    match chain::verify_line(line, key, &sig) {
        Ok(()) => Verdict::Verified,
        Err(_) => fail("the signature does not match"),
    }
}

fn verdict_text(v: &Verdict, owner: &str) -> String {
    match v {
        Verdict::Verified => format!("Verified: signed by {owner} audit key"),
        Verdict::NotSignedYet => "Not signed yet".to_owned(),
        Verdict::Failed(w) => format!("Could not be verified: {w}"),
    }
}

/// A row with every string cleaned of control and bidirectional
/// characters and cut to its bound (remote text).
pub fn clean_row(mut r: Row) -> Row {
    use crate::index::{MAX_COMMAND, MAX_FIELD};
    let c = |s: &mut Option<String>, max: usize| {
        if let Some(x) = s {
            *x = query::clean(x, max);
        }
    };
    c(&mut r.command, MAX_COMMAND);
    for s in [
        &mut r.cwd,
        &mut r.host,
        &mut r.user,
        &mut r.session_name,
        &mut r.window_title,
        &mut r.tab_title,
        &mut r.elevated,
        &mut r.elevated_by,
        &mut r.text,
        &mut r.state,
    ] {
        c(s, MAX_FIELD);
    }
    c(&mut r.excerpt, proto::MAX_EXCERPT_BYTES);
    if let Some(o) = &mut r.out {
        o.state = query::clean(&o.state, 16);
    }
    r
}

// --------------------------------------------------------------- answers

#[derive(Clone, Debug, PartialEq, Eq)]
enum Done {
    Hits(Hits),
    Timeline(Timeline),
    Details(Box<WireDetails>),
    Output(OutPage),
    Panes(Vec<PaneSummary>),
    Verify(VerifySummary),
    Records(crate::records::RecordsPage),
    Export(crate::export::ExportPart),
    Failed(String),
}

impl Done {
    fn size(&self) -> usize {
        match self {
            Self::Hits(h) => h.to_bytes().len(),
            Self::Timeline(t) => t.to_bytes().len(),
            Self::Details(d) => d.to_bytes().len(),
            Self::Output(o) => o.to_bytes().len(),
            Self::Panes(p) => p.len() * 256,
            Self::Verify(v) => v.to_bytes().len(),
            Self::Records(p) => p.to_bytes().len(),
            Self::Export(p) => p.to_bytes().len(),
            Self::Failed(s) => s.len(),
        }
        .max(64)
    }
}

/// The cache key: the source and the request as encoded (id 0).
type Key = (String, Vec<u8>);

#[derive(Debug, Default)]
struct Cache {
    map: HashMap<Key, Done>,
    order: VecDeque<Key>,
    bytes: usize,
}

impl Cache {
    fn get(&self, k: &Key) -> Option<&Done> {
        self.map.get(k)
    }

    fn put(&mut self, k: Key, d: Done) {
        let n = d.size() + k.1.len();
        if let Some(old) = self.map.insert(k.clone(), d) {
            self.bytes = self.bytes.saturating_sub(old.size() + k.1.len());
        } else {
            self.order.push_back(k);
        }
        self.bytes += n;
        while self.bytes > MAX_CACHE {
            let Some(o) = self.order.pop_front() else {
                break;
            };
            if let Some(d) = self.map.remove(&o) {
                self.bytes = self.bytes.saturating_sub(d.size() + o.1.len());
            }
        }
    }

    fn forget(&mut self, source: &str) {
        self.map.retain(|k, _| k.0 != source);
        self.order.retain(|k| k.0 != source);
        self.bytes = self.map.iter().map(|(k, d)| d.size() + k.1.len()).sum();
    }

    fn clear(&mut self) {
        *self = Self::default();
    }
}

// --------------------------------------------------------------- remotes

#[derive(Debug)]
struct Remote {
    /// `None`: the background session service.
    alias: Option<String>,
    chan: Option<u64>,
    state: SourceState,
    hello: Option<HelloInfo>,
    next_id: u32,
    /// Request id → its key.
    open: HashMap<u32, Key>,
    waiting: VecDeque<(Key, Request)>,
    /// Bad answers in a row.
    bad: u8,
}

impl Remote {
    fn new(alias: Option<String>) -> Self {
        Self {
            alias,
            chan: None,
            state: SourceState::Connecting,
            hello: None,
            next_id: 0,
            open: HashMap::new(),
            waiting: VecDeque::new(),
            bad: 0,
        }
    }

    fn label(&self) -> String {
        match &self.alias {
            Some(a) => query::clean(a, MAX_ALIAS),
            None => "the background session service".to_owned(),
        }
    }
}

/// The sentence of a source that cannot be read, from the host's
/// `close-detail` sentence (spec 29.5).
pub fn failure_state(alias: Option<&str>, detail: &str) -> SourceState {
    let product = crabitty_brand::PRODUCT_NAME;
    let d = query::clean(detail, 256);
    let host = alias.map_or_else(
        || "the background session service".to_owned(),
        |a| query::clean(a, MAX_ALIAS),
    );
    if alias.is_none() && d.contains("is not running") {
        return SourceState::NotRunning;
    }
    let s = if d.contains("no such plugin") {
        match alias {
            Some(_) => format!("The audit log on {host} is switched off."),
            None => "The audit log of the background session service is switched off.".to_owned(),
        }
    } else if d.contains("serves no such channel")
        || d.contains("is too old for this")
        || d.contains("is older than this window")
    {
        match alias {
            Some(_) => format!("{product} on {host} is too old to share its audit log; update it."),
            None => "The background session service is too old to share its audit log; restart it."
                .to_owned(),
        }
    } else if alias.is_some() && d.contains("session service.") && d.contains(" has no ") {
        format!("{host} has no {product} session service, so it keeps no audit log.")
    } else if d.starts_with("Only an administrator connection")
        || d.starts_with("Only a connection")
    {
        // The server's or the host's own sentence about who may read.
        match alias {
            Some(_) => {
                format!("Only an administrator connection can read the audit log of {host}.")
            }
            None => d.clone(),
        }
    } else if d.is_empty() {
        format!("{host} could not be read.")
    } else {
        query::clean(&format!("{host}: {d}"), 256)
    };
    SourceState::Failed(s)
}

/// One local ask of a page that waits for the reader.
#[derive(Debug)]
struct Local {
    ticket: Ticket,
    key: Key,
}

/// One source's place in a search.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Part {
    /// The cursor of its next fetch (`None`: its newest).
    cursor: Option<String>,
    /// Fetched, not shown yet, newest first.
    buf: VecDeque<Row>,
    /// Nothing more.
    done: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Snapshot {
    filter: Filter,
    limit: usize,
    parts: BTreeMap<String, Part>,
}

/// The questions the history view asks (spec 29.5): every source behind
/// one API, never blocking.
pub struct QueryApi {
    data: PathBuf,
    reader: Option<Arc<Reader>>,
    /// This instance's public key (its own details verify against it).
    local_key: Option<[u8; 32]>,
    remotes: BTreeMap<String, Remote>,
    cache: Cache,
    locals: Vec<Local>,
    next_ticket: Ticket,
    searches: VecDeque<(u64, Snapshot)>,
    next_search: u64,
    changed: bool,
}

impl std::fmt::Debug for QueryApi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QueryApi")
            .field("sources", &self.remotes.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

fn call<H: Host + ?Sized, T: Value>(host: &mut H, name: &str, args: &[u8]) -> Result<T, String> {
    let b = host.call(name, args)?;
    T::from_bytes(&b).map_err(|e| e.to_string())
}

fn host_id(alias: &str) -> String {
    format!("host:{alias}")
}

impl QueryApi {
    /// Over the data folder `data` (the pins live there).
    pub fn new(data: impl Into<PathBuf>) -> Self {
        let mut remotes = BTreeMap::new();
        remotes.insert(SERVICE.to_owned(), Remote::new(None));
        Self {
            data: data.into(),
            reader: None,
            local_key: None,
            remotes,
            cache: Cache::default(),
            locals: Vec::new(),
            next_ticket: 0,
            searches: VecDeque::new(),
            next_search: 0,
            changed: false,
        }
    }

    /// The reader thread of this instance's own log.
    pub fn set_reader(&mut self, r: Arc<Reader>) {
        self.reader = Some(r);
    }

    /// This instance's public key (hex), for its own details.
    pub fn set_local_key(&mut self, key: Option<&str>) {
        self.local_key = key.and_then(chain::unhex::<32>);
    }

    /// The sources, `local` first.
    pub fn sources(&self) -> Vec<SourceInfo> {
        let mut v = vec![SourceInfo {
            id: LOCAL.to_owned(),
            title: "This window".to_owned(),
            state: SourceState::Ready,
            machine: None,
            note: None,
        }];
        for (id, r) in &self.remotes {
            v.push(SourceInfo {
                id: id.clone(),
                title: match &r.alias {
                    Some(a) => query::clean(a, MAX_ALIAS),
                    None => "Sessions on this computer".to_owned(),
                },
                state: r.state.clone(),
                machine: r
                    .hello
                    .as_ref()
                    .and_then(|h| h.machine.as_deref())
                    .map(|m| query::clean(m, 255)),
                note: r.alias.is_some().then_some(HOST_NOTE),
            });
        }
        v
    }

    /// Adds a host by SSH alias and starts reading it.
    pub fn add_host<H: Host + ?Sized>(&mut self, host: &mut H, alias: &str) -> Result<(), String> {
        if !alias_ok(alias) {
            return Err("This is not an SSH alias.".to_owned());
        }
        let id = host_id(alias);
        if self.remotes.contains_key(&id) {
            return Ok(());
        }
        if self.remotes.len() > MAX_HOSTS {
            return Err("Too many hosts are listed; remove one first.".to_owned());
        }
        self.remotes
            .insert(id.clone(), Remote::new(Some(alias.to_owned())));
        self.connect(host, &id);
        self.changed = true;
        Ok(())
    }

    /// Removes a host (its pin stays).
    pub fn remove_host<H: Host + ?Sized>(&mut self, host: &mut H, alias: &str) {
        let id = host_id(alias);
        if let Some(r) = self.remotes.remove(&id)
            && let Some(c) = r.chan
        {
            let _ = host.call(
                crabitty_plugin_rpc::remote::names::CHANNELS_CLOSE,
                &(c,).to_bytes(),
            );
        }
        self.cache.forget(&id);
        self.changed = true;
    }

    /// Accepts a host's changed audit key: it is pinned from now on.
    pub fn accept_key(&mut self, alias: &str) -> Result<(), String> {
        let r = self
            .remotes
            .get_mut(&host_id(alias))
            .ok_or_else(|| "This host is not listed.".to_owned())?;
        let key = r
            .hello
            .as_ref()
            .and_then(|h| h.public_key.as_deref())
            .and_then(chain::unhex::<32>)
            .ok_or_else(|| "This host has not said its key yet.".to_owned())?;
        write_pin(&self.data, alias, &key).map_err(|_| "The key could not be saved.".to_owned())?;
        if matches!(r.state, SourceState::KeyChanged(_)) {
            r.state = SourceState::Ready;
        }
        self.changed = true;
        Ok(())
    }

    /// Drops the answers kept for `source` (its log grew): the next
    /// question asks it again. Questions out stay out.
    pub fn forget(&mut self, source: &str) {
        self.cache.forget(source);
    }

    /// The history tab closed: every answer kept is dropped and the
    /// channels close (hosts stay listed).
    pub fn close<H: Host + ?Sized>(&mut self, host: &mut H) {
        self.cache.clear();
        self.searches.clear();
        for r in self.remotes.values_mut() {
            if let Some(c) = r.chan.take() {
                let _ = host.call(
                    crabitty_plugin_rpc::remote::names::CHANNELS_CLOSE,
                    &(c,).to_bytes(),
                );
            }
            r.open.clear();
            r.waiting.clear();
            r.hello = None;
            r.state = SourceState::Connecting;
        }
        for l in self.locals.drain(..) {
            if let Some(rd) = &self.reader {
                rd.cancel(l.ticket);
            }
        }
    }

    fn connect<H: Host + ?Sized>(&mut self, host: &mut H, id: &str) {
        let Some(r) = self.remotes.get_mut(id) else {
            return;
        };
        if r.chan.is_some() {
            return;
        }
        let args = (
            r.alias.clone(),
            PLUGIN_ID.to_owned(),
            proto::CHANNEL.to_owned(),
        )
            .to_bytes();
        match call::<H, Result<u64, WitError>>(
            host,
            crabitty_plugin_rpc::capture::names::OPEN_HOST,
            &args,
        ) {
            Ok(Ok(c)) => {
                r.chan = Some(c);
                r.state = SourceState::Connecting;
            }
            Ok(Err(e)) => {
                r.state = failure_state(r.alias.as_deref(), &e.to_string());
            }
            Err(e) => {
                let product = crabitty_brand::PRODUCT_NAME;
                r.state = SourceState::Failed(if e.contains("unknown function") {
                    format!("This {product} cannot read other logs yet.")
                } else {
                    query::clean(&e, 256)
                });
            }
        }
    }

    /// Whether a channel is one this API opened.
    pub fn owns(&self, chan: u64) -> bool {
        self.remotes.values().any(|r| r.chan == Some(chan))
    }

    fn key_of(source: &str, req: &Request) -> Key {
        (source.to_owned(), proto::encode_request(0, req))
    }

    /// Asks `req` of `source` unless answered or asked already.
    fn want<H: Host + ?Sized>(&mut self, host: &mut H, source: &str, req: Request) -> Got<Done> {
        let key = Self::key_of(source, &req);
        if let Some(d) = self.cache.get(&key) {
            return Got::Ready(d.clone());
        }
        if source == LOCAL {
            if self.locals.iter().any(|l| l.key == key) {
                return Got::Loading;
            }
            let Some(rd) = self.reader.clone() else {
                return Got::Ready(Done::Failed("The log is not open yet.".into()));
            };
            let Some(ask) = ask_of(req) else {
                return Got::Ready(Done::Failed("Not available here.".into()));
            };
            self.next_ticket += 1;
            let t = self.next_ticket & !proto::SERVER_TICKET;
            self.locals.push(Local { ticket: t, key });
            rd.ask(t, ask);
            return Got::Loading;
        }
        let Some(r) = self.remotes.get_mut(source) else {
            return Got::Ready(Done::Failed("This source is not listed.".into()));
        };
        match &r.state {
            SourceState::Failed(s) => return Got::Ready(Done::Failed(s.clone())),
            SourceState::NotRunning => return Got::Ready(Done::Failed(String::new())),
            _ => {}
        }
        if r.open.values().any(|k| *k == key) || r.waiting.iter().any(|(k, _)| *k == key) {
            return Got::Loading;
        }
        if r.waiting.len() >= MAX_WAITING {
            r.waiting.pop_front();
        }
        r.waiting.push_back((key, req));
        let need = r.chan.is_none();
        if need {
            let id = source.to_owned();
            self.connect(host, &id);
            // A source that cannot be reached says so now: nothing would
            // ask again.
            if let Some(r) = self.remotes.get_mut(source) {
                let done = match &r.state {
                    SourceState::Failed(s) => Some(Done::Failed(s.clone())),
                    SourceState::NotRunning => Some(Done::Failed(String::new())),
                    _ => None,
                };
                if let Some(d) = done {
                    r.waiting.clear();
                    return Got::Ready(d);
                }
            }
        }
        self.send_waiting(host, source);
        Got::Loading
    }

    fn send_waiting<H: Host + ?Sized>(&mut self, host: &mut H, source: &str) {
        let Some(r) = self.remotes.get_mut(source) else {
            return;
        };
        let (Some(chan), Some(_)) = (r.chan, r.hello.as_ref()) else {
            return;
        };
        while r.open.len() < proto::MAX_OPEN {
            let Some((key, req)) = r.waiting.front().cloned() else {
                break;
            };
            r.next_id = r.next_id.wrapping_add(1).max(1);
            let id = r.next_id;
            let m = proto::encode_request(id, &req);
            match call::<H, Result<(), WitError>>(
                host,
                crabitty_plugin_rpc::remote::names::CHANNELS_SEND,
                &(chan, Bytes(m)).to_bytes(),
            ) {
                Ok(Ok(())) => {
                    r.waiting.pop_front();
                    r.open.insert(id, key);
                }
                // `limited`, or anything else: on the next tick.
                _ => break,
            }
        }
    }

    /// Sends what waits and retries what the channels refused for now;
    /// whether an answer arrived since the last call (the view asks
    /// again).
    pub fn pump<H: Host + ?Sized>(&mut self, host: &mut H) -> bool {
        let ids: Vec<String> = self.remotes.keys().cloned().collect();
        for id in ids {
            self.send_waiting(host, &id);
        }
        std::mem::take(&mut self.changed)
    }

    /// Questions out or waiting (the service keeps its fast timer while
    /// there are some).
    pub fn busy(&self) -> bool {
        !self.locals.is_empty()
            || self
                .remotes
                .values()
                .any(|r| !r.open.is_empty() || (!r.waiting.is_empty() && r.chan.is_some()))
    }

    /// An answer of the reader thread to one of this API's tickets.
    pub fn on_local_answer(&mut self, t: Ticket, a: Answer) {
        let Some(i) = self.locals.iter().position(|l| l.ticket == t) else {
            return;
        };
        let l = self.locals.remove(i);
        let d = match a {
            Answer::Hits(h) => Done::Hits(h),
            Answer::Timeline(t) => Done::Timeline(t),
            Answer::Details(d) => Done::Details(Box::new(WireDetails {
                id: d.row.id.clone(),
                seq: d.seq,
                lines: d.proof.lines,
                state: d.proof.state,
            })),
            Answer::Output(o) => Done::Output(o),
            Answer::Panes(p) => Done::Panes(p),
            Answer::Verify(v) => Done::Verify(v),
            Answer::Records(p) => Done::Records(p),
            Answer::Export(p) => Done::Export(p),
            Answer::Failed(e) => Done::Failed(e.sentence()),
        };
        // A cancelled search is asked again when the view asks.
        if d != Done::Failed(QueryError::Cancelled.sentence()) {
            self.cache.put(l.key, d);
        }
        self.changed = true;
    }

    /// A channel event; `false` when the channel is not this API's.
    pub fn on_channel<H: Host + ?Sized>(&mut self, host: &mut H, e: &ChannelEvent) -> bool {
        let chan = match e {
            ChannelEvent::Opened(o) => o.chan,
            ChannelEvent::Data(c, _) | ChannelEvent::Closed(c, _) => *c,
        };
        let Some(id) = self
            .remotes
            .iter()
            .find(|(_, r)| r.chan == Some(chan))
            .map(|(k, _)| k.clone())
        else {
            return false;
        };
        match e {
            ChannelEvent::Opened(_) => {
                let m = proto::encode_request(0, &Request::Hello(vec![proto::PROTO]));
                let _ = call::<H, Result<(), WitError>>(
                    host,
                    crabitty_plugin_rpc::remote::names::CHANNELS_SEND,
                    &(chan, Bytes(m)).to_bytes(),
                );
            }
            ChannelEvent::Data(_, bytes) => self.on_data(host, &id, bytes),
            ChannelEvent::Closed(_, why) => {
                let detail = call::<H, Option<String>>(
                    host,
                    crabitty_plugin_rpc::capture::names::CLOSE_DETAIL,
                    &(chan,).to_bytes(),
                )
                .ok()
                .flatten();
                self.lost(&id, *why, detail.as_deref());
            }
        }
        self.changed = true;
        true
    }

    fn lost(&mut self, id: &str, why: CloseReason, detail: Option<&str>) {
        let Some(r) = self.remotes.get_mut(id) else {
            return;
        };
        r.chan = None;
        let state = match detail {
            Some(d) => failure_state(r.alias.as_deref(), d),
            None => match (&r.state, why) {
                // Closed by the server after it said why (its sentence is
                // the state already).
                (SourceState::Failed(_), _) => r.state.clone(),
                (_, CloseReason::Normal) if r.hello.is_some() => SourceState::Connecting,
                _ => failure_state(r.alias.as_deref(), ""),
            },
        };
        let sentence = match &state {
            SourceState::Failed(s) => s.clone(),
            SourceState::NotRunning => String::new(),
            _ => format!("The connection to {} closed.", r.label()),
        };
        let keys: Vec<Key> = r.open.drain().map(|(_, k)| k).collect();
        r.hello = None;
        r.state = state;
        for k in keys {
            self.cache.put(k, Done::Failed(sentence.clone()));
        }
    }

    fn on_data<H: Host + ?Sized>(&mut self, host: &mut H, id: &str, bytes: &[u8]) {
        let Some(r) = self.remotes.get_mut(id) else {
            return;
        };
        let parsed = proto::decode_reply(bytes);
        let Ok((rid, reply)) = parsed else {
            r.bad += 1;
            if r.bad >= proto::MAX_BAD {
                let label = r.label();
                if let Some(c) = r.chan {
                    let _ = host.call(
                        crabitty_plugin_rpc::remote::names::CHANNELS_CLOSE,
                        &(c,).to_bytes(),
                    );
                }
                r.state = SourceState::Failed(format!("The answers of {label} could not be read."));
                let id = id.to_owned();
                self.lost(&id, CloseReason::Normal, None);
            }
            return;
        };
        r.bad = 0;
        if let Reply::Hello(h) = &reply {
            self.on_hello(id, h.clone());
            self.send_waiting(host, id);
            return;
        }
        if let Reply::Error(Code::Refused, s) = &reply {
            // Refused before any question: the whole source.
            r.state = failure_state(r.alias.as_deref(), s);
            return;
        }
        let Some(key) = r.open.remove(&rid) else {
            // An answer to nothing this side asked: ignored.
            return;
        };
        if matches!(reply, Reply::Error(Code::Busy | Code::Cancelled, _)) {
            // Not an answer: the view asks again.
            self.send_waiting(host, id);
            return;
        }
        let d = match reply {
            Reply::Hits(mut h) => {
                h.rows = h.rows.into_iter().map(clean_row).collect();
                h.note = h.note.map(|n| query::clean(&n, 256));
                Done::Hits(h)
            }
            Reply::Timeline(mut t) => {
                t.rows = t.rows.into_iter().map(clean_row).collect();
                Done::Timeline(t)
            }
            Reply::Details(d) => Done::Details(d),
            Reply::Output(o) => Done::Output(o),
            Reply::Panes(p) => Done::Panes(
                p.panes
                    .into_iter()
                    .map(|mut x| {
                        for v in [
                            &mut x.session_name,
                            &mut x.window_title,
                            &mut x.tab_title,
                            &mut x.host,
                        ]
                        .into_iter()
                        .flatten()
                        {
                            *v = query::clean(v, crate::index::MAX_FIELD);
                        }
                        x
                    })
                    .collect(),
            ),
            Reply::Verify(mut v) => {
                v.text = query::clean_lines(&v.text, 4096);
                Done::Verify(v)
            }
            Reply::Records(mut p) => {
                p.rows = p
                    .rows
                    .into_iter()
                    .map(|mut x| {
                        x.row = crate::records::cleaned(x.row);
                        x
                    })
                    .collect();
                Done::Records(p)
            }
            Reply::Export(p) => Done::Export(p),
            // A request this server does not know: only a newer one than
            // the server's version asks one (every server of version 1
            // knows the others).
            Reply::Error(Code::Unsupported, _) => Done::Failed(match &r.alias {
                Some(_) => format!(
                    "{} runs an older version that cannot answer this.",
                    r.label()
                ),
                None => SERVICE_TOO_OLD.to_owned(),
            }),
            Reply::Error(_, s) => Done::Failed(format!("{}: {}", r.label(), query::clean(&s, 256))),
            Reply::Hello(_) | Reply::Cancelled => return,
        };
        self.cache.put(key, d);
        self.send_waiting(host, id);
    }

    fn on_hello(&mut self, id: &str, h: HelloInfo) {
        let Some(r) = self.remotes.get_mut(id) else {
            return;
        };
        let key = h.public_key.as_deref().and_then(chain::unhex::<32>);
        r.state = if h.proto != proto::PROTO {
            let product = crabitty_brand::PRODUCT_NAME;
            SourceState::Failed(format!(
                "{product} on {} speaks another version of the audit log's protocol; update both.",
                r.label()
            ))
        } else {
            match (&r.alias, key) {
                (Some(a), Some(k)) => match read_pin(&self.data, a) {
                    None => {
                        let _ = write_pin(&self.data, a, &k);
                        SourceState::Ready
                    }
                    Some(p) if p == k => SourceState::Ready,
                    Some(_) => SourceState::KeyChanged(format!(
                        "The audit key of {} has changed.",
                        r.label()
                    )),
                },
                _ => SourceState::Ready,
            }
        };
        r.hello = Some(h);
    }

    /// The pinned key of a source (the service: the key it said; local:
    /// this instance's).
    fn key_for(&self, source: &str) -> Option<[u8; 32]> {
        if source == LOCAL {
            return self.local_key;
        }
        let r = self.remotes.get(source)?;
        match &r.alias {
            Some(a) => read_pin(&self.data, a),
            None => r
                .hello
                .as_ref()
                .and_then(|h| h.public_key.as_deref())
                .and_then(chain::unhex::<32>),
        }
    }

    fn owner(&self, source: &str) -> String {
        match self.remotes.get(source).and_then(|r| r.alias.as_ref()) {
            Some(a) => format!("{}'s", query::clean(a, MAX_ALIAS)),
            None if source == LOCAL => "this computer's".to_owned(),
            None => "the session service's".to_owned(),
        }
    }

    // ------------------------------------------------------- questions

    /// A page of a search over `sources`, newest first (spec 29.5).
    pub fn search<H: Host + ?Sized>(
        &mut self,
        host: &mut H,
        sources: &[String],
        filter: &Filter,
        cursor: Option<&str>,
        limit: usize,
    ) -> SearchPage {
        let limit = limit.clamp(1, query::MAX_LIMIT);
        let filter = filter.clone().bounded();
        let mut note = None;
        let snap = cursor
            .and_then(|c| c.strip_prefix('q'))
            .and_then(|n| n.parse::<u64>().ok())
            .and_then(|n| self.searches.iter().find(|(k, _)| *k == n))
            .map(|(_, s)| s.clone());
        let mut snap = match snap {
            Some(s) if s.filter == filter => s,
            other => {
                if cursor.is_some() && other.is_none() {
                    note = Some(NOTE_RESTARTED.to_owned());
                }
                Snapshot {
                    filter: filter.clone(),
                    limit,
                    parts: sources
                        .iter()
                        .take(MAX_HOSTS + 2)
                        .map(|s| (s.clone(), Part::default()))
                        .collect(),
                }
            }
        };
        // Fill each part from the answers known; ask what is missing.
        let mut states: BTreeMap<String, PartState> = BTreeMap::new();
        let names: Vec<String> = snap.parts.keys().cloned().collect();
        for name in names {
            let mut st = PartState::Done;
            loop {
                let part = &snap.parts[&name];
                if part.done || part.buf.len() >= limit {
                    break;
                }
                let req = Request::Search {
                    filter: filter.clone(),
                    cursor: part.cursor.clone(),
                    limit: limit as u32,
                };
                match self.want(host, &name, req) {
                    Got::Loading => {
                        st = PartState::Loading;
                        break;
                    }
                    Got::Ready(Done::Hits(h)) => {
                        let part = snap.parts.get_mut(&name).expect("part");
                        if let Some(n) = &h.note {
                            note.get_or_insert_with(|| n.clone());
                        }
                        part.buf.extend(h.rows.iter().cloned());
                        part.done = h.done || h.next.is_none();
                        part.cursor = h.next.clone();
                    }
                    Got::Ready(Done::Failed(s)) => {
                        let part = snap.parts.get_mut(&name).expect("part");
                        part.done = true;
                        if !s.is_empty() {
                            st = PartState::Failed(s);
                        }
                        break;
                    }
                    Got::Ready(_) => break,
                }
            }
            states.insert(name, st);
        }
        // Merge by start time, newest first.
        let mut rows = Vec::new();
        while rows.len() < limit {
            let best = snap
                .parts
                .iter()
                .filter_map(|(n, p)| p.buf.front().map(|r| (n.clone(), r.at)))
                .max_by_key(|(_, at)| *at);
            let Some((n, _)) = best else {
                break;
            };
            let Some(r) = snap.parts.get_mut(&n).and_then(|p| p.buf.pop_front()) else {
                break;
            };
            rows.push((n, r));
        }
        let pending = states.values().any(|s| *s == PartState::Loading);
        let more = snap.parts.values().any(|p| !p.done || !p.buf.is_empty());
        let next = more.then(|| {
            self.next_search += 1;
            let k = self.next_search;
            self.searches.push_back((k, snap.clone()));
            while self.searches.len() > MAX_SEARCHES {
                self.searches.pop_front();
            }
            format!("q{k}")
        });
        SearchPage {
            rows,
            next,
            parts: states.into_iter().collect(),
            pending,
            note,
        }
    }

    /// A page of one pane's timeline in `source`.
    #[allow(clippy::too_many_arguments)]
    pub fn timeline<H: Host + ?Sized>(
        &mut self,
        host: &mut H,
        source: &str,
        run: &str,
        pane: u64,
        at: &At,
        before: usize,
        after: usize,
    ) -> Got<Result<Timeline, String>> {
        let req = Request::Timeline {
            run: run.to_owned(),
            pane,
            at: at.clone(),
            before: before.min(query::MAX_AROUND) as u32,
            after: after.min(query::MAX_AROUND) as u32,
        };
        match self.want(host, source, req) {
            Got::Loading => Got::Loading,
            Got::Ready(Done::Timeline(t)) => Got::Ready(Ok(t)),
            Got::Ready(d) => Got::Ready(Err(failed(d))),
        }
    }

    /// A record's details in `source`, with its proof checked against the
    /// source's key.
    pub fn details<H: Host + ?Sized>(
        &mut self,
        host: &mut H,
        source: &str,
        row: &str,
    ) -> Got<Result<DetailsView, String>> {
        match self.want(host, source, Request::Details(row.to_owned())) {
            Got::Loading => Got::Loading,
            Got::Ready(Done::Details(d)) => {
                let key = self.key_for(source);
                Got::Ready(details_view(&d, key.as_ref(), &self.owner(source)))
            }
            Got::Ready(d) => Got::Ready(Err(failed(d))),
        }
    }

    /// A page of a command's stored output in `source`.
    pub fn output<H: Host + ?Sized>(
        &mut self,
        host: &mut H,
        source: &str,
        row: &str,
        from: u64,
        max: usize,
    ) -> Got<Result<OutPage, String>> {
        // This instance's own log is not read over a channel: its pages
        // may be as large as the engine gives (1 MiB).
        let cap = if source == LOCAL {
            1 << 20
        } else {
            proto::MAX_OUTPUT
        };
        let req = Request::Output {
            row: row.to_owned(),
            from,
            max: max.clamp(1, cap) as u32,
        };
        match self.want(host, source, req) {
            Got::Loading => Got::Loading,
            Got::Ready(Done::Output(o)) => Got::Ready(Ok(o)),
            Got::Ready(d) => Got::Ready(Err(failed(d))),
        }
    }

    /// The panes of `source`.
    pub fn panes<H: Host + ?Sized>(
        &mut self,
        host: &mut H,
        source: &str,
        from: Option<u64>,
        to: Option<u64>,
    ) -> Got<Result<Vec<PaneSummary>, String>> {
        match self.want(host, source, Request::Panes { from, to }) {
            Got::Loading => Got::Loading,
            Got::Ready(Done::Panes(p)) => Got::Ready(Ok(p)),
            Got::Ready(d) => Got::Ready(Err(failed(d))),
        }
    }

    /// What the verifier says about `source`'s log.
    pub fn verify<H: Host + ?Sized>(
        &mut self,
        host: &mut H,
        source: &str,
    ) -> Got<Result<VerifySummary, String>> {
        match self.want(host, source, Request::Verify) {
            Got::Loading => Got::Loading,
            Got::Ready(Done::Verify(v)) => Got::Ready(Ok(v)),
            Got::Ready(d) => Got::Ready(Err(failed(d))),
        }
    }
}

impl QueryApi {
    /// A page of the record list of `source` as its own list shows it
    /// (`Records`), for the list's `filter`.
    pub fn records<H: Host + ?Sized>(
        &mut self,
        host: &mut H,
        source: &str,
        filter: &crate::service::Filter,
        cursor: Option<&str>,
        limit: usize,
    ) -> Got<Result<crate::records::RecordsPage, String>> {
        let req = Request::Records {
            filter: filter.clone(),
            cursor: cursor.map(str::to_owned),
            limit: limit.clamp(1, crate::records::MAX_ROWS) as u32,
        };
        match self.want(host, source, req) {
            Got::Loading => Got::Loading,
            Got::Ready(Done::Records(p)) => Got::Ready(Ok(p)),
            Got::Ready(d) => Got::Ready(Err(failed(d))),
        }
    }

    /// A page of `source`'s own chain for an export (`Export`), from
    /// `cursor` (`None`: the start). Each page is asked once: forget the
    /// source's answers ([`QueryApi::forget`]) to ask the first page again.
    pub fn export_part<H: Host + ?Sized>(
        &mut self,
        host: &mut H,
        source: &str,
        cursor: Option<&str>,
    ) -> Got<Result<crate::export::ExportPart, String>> {
        let req = Request::Export {
            cursor: cursor.map(str::to_owned),
            max: crate::export::MAX_PART_BYTES as u32,
        };
        match self.want(host, source, req) {
            Got::Loading => Got::Loading,
            Got::Ready(Done::Export(p)) => Got::Ready(Ok(p)),
            Got::Ready(d) => Got::Ready(Err(failed(d))),
        }
    }

    /// A record of `source` as its `Details` answer gives it, with what its
    /// proof says checked against the source's key, in words.
    pub fn record_details<H: Host + ?Sized>(
        &mut self,
        host: &mut H,
        source: &str,
        row: &str,
    ) -> Got<Result<(Box<WireDetails>, String), String>> {
        match self.want(host, source, Request::Details(row.to_owned())) {
            Got::Loading => Got::Loading,
            Got::Ready(Done::Details(d)) => {
                let key = self.key_for(source);
                let verdict = check_proof(&d.lines, &d.state, key.as_ref());
                let verdict = if d
                    .lines
                    .first()
                    .and_then(|l| record::parse_line(l.as_bytes()).ok())
                    .is_some_and(|r| r.seq != d.seq)
                {
                    Verdict::Failed("the record is not the one asked for".into())
                } else {
                    verdict
                };
                Got::Ready(Ok((d, verdict_text(&verdict, &self.owner(source)))))
            }
            Got::Ready(d) => Got::Ready(Err(failed(d))),
        }
    }
}

fn failed(d: Done) -> String {
    match d {
        Done::Failed(s) if s.is_empty() => "The background session service is not running.".into(),
        Done::Failed(s) => s,
        _ => "The answer did not fit the question.".into(),
    }
}

fn ask_of(req: Request) -> Option<Ask> {
    Some(match req {
        Request::Search {
            filter,
            cursor,
            limit,
        } => Ask::Search {
            filter,
            cursor,
            limit: limit as usize,
            bytes: usize::MAX,
        },
        Request::Timeline {
            run,
            pane,
            at,
            before,
            after,
        } => Ask::Timeline {
            run,
            pane,
            at,
            before: before as usize,
            after: after as usize,
        },
        Request::Details(row) => Ask::Details { row },
        Request::Output { row, from, max } => Ask::Output {
            row,
            from,
            max: max as usize,
        },
        Request::Panes { from, to } => Ask::Panes { from, to },
        Request::Verify => Ask::Verify,
        // This window's own list reads its log directly.
        Request::Hello(_)
        | Request::Cancel(_)
        | Request::Records { .. }
        | Request::Export { .. } => return None,
    })
}

/// A details answer as the view shows it: the row and its fields from the
/// proof's first line, and the proof checked against `key`.
pub fn details_view(
    d: &WireDetails,
    key: Option<&[u8; 32]>,
    owner: &str,
) -> Result<DetailsView, String> {
    let first = d
        .lines
        .first()
        .ok_or_else(|| "The answer held no record.".to_owned())?;
    let rec = record::parse_line(first.as_bytes())
        .map_err(|_| "The record could not be read.".to_owned())?;
    let verdict = if rec.seq != d.seq {
        Verdict::Failed("the record is not the one asked for".into())
    } else {
        check_proof(&d.lines, &d.state, key)
    };
    let row = clean_row(Row::from_record(d.id.clone(), &rec, false));
    Ok(DetailsView {
        fields: query::fields(&rec),
        row,
        seq: rec.seq,
        verdict_text: verdict_text(&verdict, owner),
        verdict,
    })
}

// ------------------------------------------------- the service's part

/// The service's timer while questions are out (the host's shortest).
pub const FAST_TIMER_MS: u32 = 100;

/// What the service holds for the `audit` channel: the reader thread of its
/// own log, the serving side ([`proto::Server`]), the reading side
/// ([`QueryApi`]) and the fast timer that carries answers out.
pub struct Audit {
    data: PathBuf,
    reader: Option<Arc<Reader>>,
    out: Arc<dyn query::OutputSource>,
    /// The serving side.
    pub server: proto::Server,
    api: QueryApi,
    fast: Option<u64>,
    last_seq: Option<u64>,
    changed: bool,
}

impl std::fmt::Debug for Audit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Audit")
            .field("data", &self.data)
            .finish_non_exhaustive()
    }
}

struct Io<'a, H: Host + ?Sized> {
    host: &'a mut H,
    reader: Option<&'a Arc<Reader>>,
    rec: Option<&'a mut crate::recorder::Recorder>,
    info: &'a proto::ServeInfo,
}

impl<H: Host + ?Sized> proto::ServerIo for Io<'_, H> {
    fn send(&mut self, chan: u64, bytes: &[u8]) -> Result<(), bool> {
        match call::<H, Result<(), WitError>>(
            self.host,
            crabitty_plugin_rpc::remote::names::CHANNELS_SEND,
            &(chan, Bytes(bytes.to_vec())).to_bytes(),
        ) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(WitError::Limited)) => Err(true),
            _ => Err(false),
        }
    }
    fn close(&mut self, chan: u64) {
        let _ = self.host.call(
            crabitty_plugin_rpc::remote::names::CHANNELS_CLOSE,
            &(chan,).to_bytes(),
        );
    }
    fn ask(&mut self, t: Ticket, a: Ask) {
        if let Some(r) = self.reader {
            r.ask(t, a);
        }
    }
    fn cancel(&mut self, t: Ticket) -> bool {
        self.reader.is_some_and(|r| r.cancel(t))
    }
    fn access(&mut self, b: &record::Body) {
        if let Some(rec) = self.rec.as_deref_mut() {
            rec.put(b);
            let _ = rec.log.end_batch();
        }
    }
    fn info(&mut self) -> proto::ServeInfo {
        self.info.clone()
    }
}

impl Audit {
    /// For the data folder `data`.
    pub fn new(data: impl Into<PathBuf>) -> Self {
        let data = data.into();
        Self {
            api: QueryApi::new(&data),
            data,
            reader: None,
            out: Arc::new(query::NoOutput),
            server: proto::Server::new(),
            fast: None,
            last_seq: None,
            changed: false,
        }
    }

    /// Runs `f` on the reading side, then keeps the fast timer while its
    /// questions are out (what the history view's calls go through).
    pub fn with_api<H: Host + ?Sized, T>(
        &mut self,
        host: &mut H,
        f: impl FnOnce(&mut QueryApi, &mut H) -> T,
    ) -> T {
        let _ = self.reader();
        let v = f(&mut self.api, host);
        self.keep_timer(host);
        v
    }

    /// Whether answers arrived for the reading side since the last call
    /// (the view asks again: `views.invalidate`).
    pub fn take_changed(&mut self) -> bool {
        std::mem::take(&mut self.changed)
    }

    /// The stored-output reader (before the first question; until then,
    /// and without it, output reads as "none stored").
    pub fn set_output(&mut self, out: Arc<dyn query::OutputSource>) {
        if self.reader.is_none() {
            self.out = out;
        }
    }

    fn reader(&mut self) -> Option<Arc<Reader>> {
        if self.reader.is_none()
            && let Ok(r) = Reader::spawn(self.data.clone(), Arc::clone(&self.out))
        {
            let r = Arc::new(r);
            self.api.set_reader(Arc::clone(&r));
            self.reader = Some(r);
        }
        self.reader.clone()
    }

    /// The reading side (its reader thread started).
    pub fn api(&mut self) -> &mut QueryApi {
        let _ = self.reader();
        &mut self.api
    }

    /// The log grew to `next_seq`: the reader brings its index up to date
    /// while idle.
    pub fn grew(&mut self, next_seq: Option<u64>) {
        if next_seq != self.last_seq {
            self.last_seq = next_seq;
            if let Some(r) = &self.reader {
                r.nudge();
            }
        }
    }

    /// `channels2-guest.on-channel-peer`.
    pub fn on_peer(&mut self, p: crabitty_plugin_rpc::remote::ChannelPeer) {
        self.server.on_peer(p);
    }

    /// `channels-guest.on-channel`: a channel this instance opened goes to
    /// the reading side, every other to the serving side.
    pub fn on_channel<H: Host + ?Sized>(
        &mut self,
        host: &mut H,
        e: ChannelEvent,
        info: &proto::ServeInfo,
        rec: Option<&mut crate::recorder::Recorder>,
    ) {
        let chan = match &e {
            ChannelEvent::Opened(o) => o.chan,
            ChannelEvent::Data(c, _) | ChannelEvent::Closed(c, _) => *c,
        };
        if self.api.owns(chan) {
            self.changed |= self.api.on_channel(host, &e);
        } else {
            let reader = self.reader();
            let mut io = Io {
                host: &mut *host,
                reader: reader.as_ref(),
                rec,
                info,
            };
            self.server.on_event(&mut io, e);
            self.server.flush(&mut io);
        }
        self.keep_timer(host);
    }

    /// Whether `guest.on-timer`'s argument is the fast timer.
    pub fn is_fast_timer(&self, args: &[u8]) -> bool {
        self.fast.is_some() && u64::from_bytes(args).ok() == self.fast
    }

    /// The fast timer: answers taken from the reader and sent, waiting
    /// messages retried; whether the reading side has news (the view asks
    /// again).
    pub fn tick<H: Host + ?Sized>(
        &mut self,
        host: &mut H,
        info: &proto::ServeInfo,
        rec: Option<&mut crate::recorder::Recorder>,
    ) -> bool {
        if let Some(r) = self.reader.clone() {
            for (t, a) in r.take() {
                if t & proto::SERVER_TICKET != 0 {
                    self.server.on_answer(t, a);
                } else {
                    self.api.on_local_answer(t, a);
                }
            }
            let mut io = Io {
                host: &mut *host,
                reader: Some(&r),
                rec,
                info,
            };
            self.server.flush(&mut io);
        }
        let changed = self.api.pump(host);
        self.changed |= changed;
        self.keep_timer(host);
        changed
    }

    /// Questions or answers in flight: keep the fast timer, else stop it.
    pub fn keep_timer<H: Host + ?Sized>(&mut self, host: &mut H) {
        let busy = self.server.busy()
            || self.api.busy()
            || self.reader.as_ref().is_some_and(|r| r.outstanding() > 0);
        match (busy, self.fast) {
            (true, None) => {
                if let Ok(Ok(id)) = call::<H, Result<u64, WitError>>(
                    host,
                    "timers.start",
                    &(FAST_TIMER_MS, true).to_bytes(),
                ) {
                    self.fast = Some(id);
                }
            }
            (false, Some(id)) => {
                let _ = host.call("timers.cancel", &(id,).to_bytes());
                self.fast = None;
            }
            _ => {}
        }
    }
}
