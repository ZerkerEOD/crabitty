//! Reading logs (plugins spec 29.5): this instance's own log through the
//! reader thread, the session daemon of this machine and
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
//!
//! A search over a scope ([`QueryApi::search_scope`], [`crate::scope`])
//! contacts marked computers quietly (`channels4.open-host-quiet`: no
//! password window, at most [`QUIET_TIMEOUT_MS`]), only once the scope has
//! rested [`REST_MS`], at most [`DIAL_CONCURRENCY`] at a time and
//! [`MAX_OPEN_HOSTS`] open; a computer that could not be read is not
//! contacted again for [`FAILURE_MEMORY_MS`] unless the person asks
//! ([`QueryApi::try_again`]). Only [`QueryApi::sign_in`] opens the
//! interactive connection. Rows of this computer never wait for a host.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crabitty_plugin_rpc::api::WitError;
use crabitty_plugin_rpc::hosts::{self as rh, ReachKind};
use crabitty_plugin_rpc::remote::{ChannelEvent, CloseReason};
use crabitty_plugin_rpc::value::{Bytes, Value};

use crate::chain;
use crate::clock::{Clock, SystemClock};
use crate::directory::{self, Directory};
use crate::proto::{self, Code, HelloInfo, Reply, Request, WireDetails};
use crate::query::{
    self, At, Filter, Hits, OutPage, PaneSummary, ProofState, QueryError, RemoteFact, Row, RowVia,
    Timeline, VerifySummary,
};
use crate::reader::{Answer, Ask, Reader, Ticket};
use crate::record;
use crate::scope::Scope;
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
/// Hosts one search reads at most.
pub const MAX_SCOPE_HOSTS: usize = 512;
/// Hosts being contacted at once; the others wait.
pub const DIAL_CONCURRENCY: usize = 6;
/// Channels to hosts open at once (the plugin host allows a plugin 16:
/// the service's channel and room to spare); the least recently asked idle
/// host is closed first.
pub const MAX_OPEN_HOSTS: usize = 12;
/// Memory for one source's answers, inside [`MAX_CACHE`]: one source
/// cannot push out another's.
pub const PER_SOURCE_CACHE: usize = 4 << 20;
/// Pages a host is asked for at a time until its rows are reached.
pub const REMOTE_FIRST_PAGE: usize = 1;
/// How long a quiet contact may take (the host's own deadline).
pub const QUIET_TIMEOUT_MS: u32 = 8_000;
/// How long a scope must stay the same before new hosts are contacted.
pub const REST_MS: u64 = 700;
/// How long a host that could not be read is not contacted again.
pub const FAILURE_MEMORY_MS: u64 = 120_000;
/// A channel to a host with no question for this long is closed.
pub const IDLE_CLOSE_MS: u64 = 300_000;
/// The published host list is read at most this often.
pub const DIRECTORY_EVERY_MS: u64 = 10_000;
/// A row of this computer and a host's own row of the same command are one
/// hit when their starts lie at most this far apart.
pub const FOLD_WINDOW_MS: u64 = 2_000;
/// The extension of the file that keeps the machine name a host gave
/// (`remotes/<hex>.name`, beside its pin).
pub const NAME_SUFFIX: &str = "name";
/// Questions waiting per source.
pub const MAX_WAITING: usize = 32;
/// Longest SSH alias.
pub const MAX_ALIAS: usize = 255;

/// The source id of this instance's own log.
pub const LOCAL: &str = "local";
/// The source id of the session daemon.
pub const SERVICE: &str = "service";
/// The note of a search whose cursor was forgotten.
pub const NOTE_RESTARTED: &str = "This list was started again from the newest entries.";
/// What the record list says when the session daemon is older
/// than the window and cannot list its records.
pub const SERVICE_TOO_OLD: &str = "The session daemon is older than this window and cannot list its records. Its commands are in the History tab.";
/// What a host's log holds (the view says it where it lists a host).
pub const HOST_NOTE: &str = concat!(
    "This holds only what ran in sessions of the session daemon on that machine, ",
    "not what ran in its other terminals."
);
/// The note of a search whose session daemon is older than `SearchIn`.
pub const NOTE_FILTERED_HERE: &str = "The session daemon is older; its results are filtered here.";
/// What the details of a folded hit add.
pub const NOTE_ALSO_HERE: &str = "Also recorded on this computer.";
/// What Windows says instead of a sign-in action.
pub const WINDOWS_KEY_ONLY: &str = "Windows can only search computers that sign in with a key. Add a key with the SSH Manager, then try again.";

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
    /// The session daemon does not run: nothing to read,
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

/// How a remote computer of a search stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reach {
    /// Not contacted yet (the scope is resting, or other hosts are being
    /// contacted first).
    Waiting,
    /// Being contacted.
    Connecting,
    /// Answering: rows this search got from it so far.
    Ready(usize),
    /// Answering, but its audit key differs from the pinned one (the
    /// sentence says so): rows so far.
    KeyChanged(usize, String),
    /// It could not be read: why, and the sentence a person reads.
    Failed(ReachKind, String),
}

/// A row of this computer folded into a host's own row of the same command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Folded {
    /// The index in [`SearchPage::rows`] of the host's row that was kept.
    pub row: usize,
    /// The source of the row of this computer (`local` or `service`).
    pub source: String,
    /// Its row id.
    pub id: String,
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
    /// Per remote computer of the scope (alias), in the scope's order.
    pub reach: Vec<(String, Reach)>,
    /// How the remote computers answered ([`summary`]), when the scope
    /// reads any.
    pub summary: Option<String>,
    /// Rows of this computer folded into hosts' rows (dropped from
    /// [`SearchPage::rows`]).
    pub folded: Vec<Folded>,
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
    write_private(data, &pin_name(alias), &format!("{}\n", chain::hex(key)))
}

/// Writes `remotes/<name>` (0600 where the system has modes) through a
/// temporary file.
fn write_private(data: &Path, name: &str, text: &str) -> std::io::Result<()> {
    let dir = data.join(REMOTES);
    store::private_dir(&dir)?;
    let path = dir.join(name);
    let tmp = dir.join(format!("{name}.tmp"));
    {
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.mode(0o600);
        }
        let mut f = o.open(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_data()?;
    }
    std::fs::rename(&tmp, &path)?;
    store::tighten(&path)
}

/// The file of the machine name a host gave: hex of the SHA-256 of the
/// alias, as its pin.
pub fn learned_name_file(alias: &str) -> String {
    format!(
        "{}.{NAME_SUFFIX}",
        chain::hex(&chain::hash(alias.as_bytes()))
    )
}

/// The machine name host `alias` gave in its last `Hello` (cleaned, at
/// most 255 bytes), kept to match this computer's records of it.
pub fn read_learned(data: &Path, alias: &str) -> Option<String> {
    use std::io::Read;
    let f = std::fs::File::open(data.join(REMOTES).join(learned_name_file(alias))).ok()?;
    let mut b = Vec::new();
    f.take(1024).read_to_end(&mut b).ok()?;
    let n = query::clean(String::from_utf8_lossy(&b).trim(), 255);
    (!n.is_empty()).then_some(n)
}

/// Keeps the machine name host `alias` gave (cleaned, at most 255 bytes,
/// 0600).
pub fn write_learned(data: &Path, alias: &str, machine: &str) -> std::io::Result<()> {
    let n = query::clean(machine.trim(), 255);
    if n.is_empty() {
        return Ok(());
    }
    write_private(data, &learned_name_file(alias), &format!("{n}\n"))
}

/// The sentence of a host that could not be read, by why (`waited_ms`:
/// how long the contact had been waiting when it ended).
pub fn reach_sentence(kind: ReachKind, alias: &str, waited_ms: u64) -> String {
    let product = crabitty_brand::PRODUCT_NAME;
    let host = query::clean(alias, MAX_ALIAS);
    match kind {
        ReachKind::Offline if waited_ms >= u64::from(QUIET_TIMEOUT_MS) => {
            format!("Offline: {host} did not answer within 8 seconds.")
        }
        ReachKind::Offline => format!("Offline: {host} could not be reached."),
        ReachKind::NeedsSignIn => {
            format!("Needs sign-in: {host} asks for a password or a key that is not loaded.")
        }
        ReachKind::HostKeyUnknown => format!(
            "Needs sign-in: the SSH host key of {host} is not known yet. Connect to it once to check the key."
        ),
        ReachKind::HostKeyChanged => {
            format!("The SSH host key of {host} has changed, so it was not contacted.")
        }
        ReachKind::NoProgram => format!(
            "No {product} there: {host} has no {product} session daemon, so it keeps no audit log."
        ),
        ReachKind::TooOld => {
            format!("Too old: {product} on {host} is too old to share its audit log; update it.")
        }
        ReachKind::NoPlugin => {
            format!("Audit switched off: the audit log on {host} is switched off.")
        }
        ReachKind::Refused => {
            format!("Only an administrator connection can read the audit log of {host}.")
        }
        ReachKind::Other => format!("{host} could not be read."),
    }
}

/// Whether an alias may be given to `channels3.open-host` (the host
/// checks it again): the alias rule the rest of the terminal applies (the
/// session transport's and the config's), within [`MAX_ALIAS`] bytes:
/// `[user@]host`, the user and the host each `[A-Za-z0-9][A-Za-z0-9._-]*`,
/// or the host a bracketed IPv6 address (`user@[fe80::1]`), nothing else.
pub fn alias_ok(a: &str) -> bool {
    fn word(w: &str) -> bool {
        let mut c = w.chars();
        c.next().is_some_and(|f| f.is_ascii_alphanumeric())
            && c.all(|x| x.is_ascii_alphanumeric() || matches!(x, '.' | '_' | '-'))
    }
    if a.is_empty() || a.len() > MAX_ALIAS || a.starts_with('-') {
        return false;
    }
    let (user, host) = match a.split_once('@') {
        Some((u, h)) => (Some(u), h),
        None => (None, a),
    };
    if user.is_some_and(|u| !word(u)) {
        return false;
    }
    if let Some(inner) = host.strip_prefix('[') {
        return inner
            .strip_suffix(']')
            .is_some_and(|v| v.parse::<std::net::Ipv6Addr>().is_ok());
    }
    word(host)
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
    if let Some(p) = &mut r.parent {
        c(&mut p.command, MAX_FIELD);
    }
    r.via = r.via.take().filter(|v| alias_ok(&v.alias)).map(|mut v| {
        c(&mut v.target, MAX_FIELD);
        c(&mut v.group, MAX_FIELD);
        v
    });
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

/// Answers kept: at most [`MAX_CACHE`] together and [`PER_SOURCE_CACHE`]
/// a source. A source over its share drops its own oldest answers; over
/// the whole, the source that holds most drops its oldest, so one host
/// that answers much cannot push out another's pages. The answer just put
/// is never the one dropped (the view would ask for it again at once).
#[derive(Debug, Default)]
struct Cache {
    map: HashMap<Key, Done>,
    order: VecDeque<Key>,
    bytes: usize,
    per: HashMap<String, usize>,
}

impl Cache {
    fn get(&self, k: &Key) -> Option<&Done> {
        self.map.get(k)
    }

    fn sub(&mut self, k: &Key, n: usize) {
        self.bytes = self.bytes.saturating_sub(n);
        if let Some(p) = self.per.get_mut(&k.0) {
            *p = p.saturating_sub(n);
            if *p == 0 {
                self.per.remove(&k.0);
            }
        }
    }

    /// Drops the oldest answer of `source` that is not `keep`.
    fn drop_oldest(&mut self, source: &str, keep: &Key) -> bool {
        let Some(i) = self.order.iter().position(|o| o.0 == source && o != keep) else {
            return false;
        };
        let Some(o) = self.order.remove(i) else {
            return false;
        };
        if let Some(d) = self.map.remove(&o) {
            self.sub(&o, d.size() + o.1.len());
        }
        true
    }

    fn put(&mut self, k: Key, d: Done) {
        let n = d.size() + k.1.len();
        if let Some(old) = self.map.insert(k.clone(), d) {
            self.sub(&k, old.size() + k.1.len());
        } else {
            self.order.push_back(k.clone());
        }
        self.bytes += n;
        *self.per.entry(k.0.clone()).or_default() += n;
        while self.per.get(&k.0).copied().unwrap_or(0) > PER_SOURCE_CACHE {
            if !self.drop_oldest(&k.0.clone(), &k) {
                break;
            }
        }
        while self.bytes > MAX_CACHE {
            let Some(big) = self
                .per
                .iter()
                .max_by_key(|(_, n)| **n)
                .map(|(s, _)| s.clone())
            else {
                break;
            };
            if !self.drop_oldest(&big, &k) {
                break;
            }
        }
    }

    /// Bytes kept for `source`.
    fn bytes_of(&self, source: &str) -> usize {
        self.per.get(source).copied().unwrap_or(0)
    }

    fn forget(&mut self, source: &str) {
        self.map.retain(|k, _| k.0 != source);
        self.order.retain(|k| k.0 != source);
        self.per.remove(source);
        self.bytes = self.map.iter().map(|(k, d)| d.size() + k.1.len()).sum();
    }

    fn clear(&mut self) {
        *self = Self::default();
    }
}

// --------------------------------------------------------------- remotes

/// A question out on a channel.
#[derive(Clone, Debug)]
struct Open {
    /// Its cache key.
    key: Key,
    /// A search an older session daemon answers without its names: the
    /// rows are narrowed here with this filter.
    here: Option<Filter>,
}

#[derive(Debug)]
struct Remote {
    /// `None`: the session daemon.
    alias: Option<String>,
    chan: Option<u64>,
    state: SourceState,
    hello: Option<HelloInfo>,
    next_id: u32,
    /// Request id → the question.
    open: HashMap<u32, Open>,
    waiting: VecDeque<(Key, Request)>,
    /// Bad answers in a row.
    bad: u8,
    /// When its contact started (monotonic ms).
    dialed_at: Option<u64>,
    /// When it was last asked something (monotonic ms).
    last_asked: u64,
    /// Listed on purpose (`add_host`, `sign_in`): kept when a scope no
    /// longer names it.
    kept: bool,
    /// Its channel is the interactive one of a sign-in.
    signed_in: bool,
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
            dialed_at: None,
            last_asked: 0,
            kept: false,
            signed_in: false,
        }
    }

    fn label(&self) -> String {
        match &self.alias {
            Some(a) => query::clean(a, MAX_ALIAS),
            None => "the session daemon".to_owned(),
        }
    }

    /// A host's open channel that answers and has nothing out.
    fn idle(&self) -> bool {
        self.alias.is_some()
            && self.chan.is_some()
            && self.hello.is_some()
            && self.open.is_empty()
            && self.waiting.is_empty()
    }
}

/// Why a host could not be read, remembered for [`FAILURE_MEMORY_MS`].
#[derive(Clone, Debug)]
struct Failure {
    at: u64,
    kind: ReachKind,
    sentence: String,
}

/// Most failures remembered.
const MAX_FAILURES: usize = 4096;

/// The scope's hosts and since when they are the same.
#[derive(Debug, Default)]
struct Rest {
    hosts: Vec<String>,
    since: u64,
    fired: bool,
}

/// The sentence of a source that cannot be read, from the host's
/// `close-detail` sentence (spec 29.5). For a host, the kind of
/// `channels4.close-kind` comes first ([`reach_sentence`]); this stays for
/// a host program that does not say the kind.
pub fn failure_state(alias: Option<&str>, detail: &str) -> SourceState {
    let product = crabitty_brand::PRODUCT_NAME;
    let d = query::clean(detail, 256);
    let host = alias.map_or_else(
        || "the session daemon".to_owned(),
        |a| query::clean(a, MAX_ALIAS),
    );
    if alias.is_none() && d.contains("is not running") {
        return SourceState::NotRunning;
    }
    let s = if d.contains("no such plugin") {
        match alias {
            Some(_) => format!("The audit log on {host} is switched off."),
            None => "The audit log of the session daemon is switched off.".to_owned(),
        }
    } else if d.contains("serves no such channel")
        || d.contains("is too old for this")
        || d.contains("is older than this window")
    {
        match alias {
            Some(_) => format!("{product} on {host} is too old to share its audit log; update it."),
            None => "The session daemon is too old to share its audit log; restart it.".to_owned(),
        }
    } else if alias.is_some() && d.contains("session daemon.") && d.contains(" has no ") {
        format!("{host} has no {product} session daemon, so it keeps no audit log.")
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

/// The kind of a failure from the host's sentence, for a host program that
/// does not say the kind (the summary counts by kind).
pub fn kind_of_detail(detail: &str) -> ReachKind {
    let d = detail.to_ascii_lowercase();
    if d.contains("no such plugin") {
        ReachKind::NoPlugin
    } else if d.contains("serves no such channel")
        || d.contains("too old")
        || d.contains("is older than")
    {
        ReachKind::TooOld
    } else if d.contains(" has no ") && d.contains("session daemon") {
        ReachKind::NoProgram
    } else if d.starts_with("only an administrator") || d.starts_with("only a connection") {
        ReachKind::Refused
    } else if d.contains("permission denied") {
        ReachKind::NeedsSignIn
    } else if d.contains("host key verification failed") || d.contains("host key has changed") {
        ReachKind::HostKeyChanged
    } else if d.contains("timed out")
        || d.contains("connection refused")
        || d.contains("could not resolve")
        || d.contains("no route to host")
        || d.contains("network is unreachable")
    {
        ReachKind::Offline
    } else {
        ReachKind::Other
    }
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
    /// Rows fetched so far.
    got: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Snapshot {
    /// Each source's filter.
    filters: BTreeMap<String, Filter>,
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
    clock: Box<dyn Clock>,
    directory: Directory,
    directory_at: Option<u64>,
    /// Alias → the machine name it gave (read from `remotes/` or heard).
    learned: BTreeMap<String, String>,
    learned_read: BTreeSet<String>,
    /// Alias → why it could not be read.
    failures: HashMap<String, Failure>,
    rest: Rest,
    rest_ms: u64,
    /// The current scope's hosts, in its order (contacted in this order).
    order: Vec<String>,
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

/// Whether a row passes the names, connection and group of `f` (what an
/// older session daemon could not check).
fn names_match(f: &Filter, r: &Row) -> bool {
    let alias = r.via.as_ref().map(|v| v.alias.to_lowercase());
    if !f.hosts.is_empty() {
        let host = r.host.as_ref().map(|h| h.to_lowercase());
        let hit = f.hosts.iter().any(|n| {
            let n = n.to_lowercase();
            host.as_ref() == Some(&n) || alias.as_ref() == Some(&n)
        });
        if !hit {
            return false;
        }
    }
    if let Some(v) = &f.via
        && alias != Some(v.to_lowercase())
    {
        return false;
    }
    if let Some(g) = &f.group {
        let mine = r
            .via
            .as_ref()
            .and_then(|v| v.group.as_ref())
            .map(|x| x.to_lowercase());
        if mine != Some(g.to_lowercase()) {
            return false;
        }
    }
    true
}

/// How the marked computers of a search answered: "{n} computers
/// searched." when none failed, else "{a} of {n} computers searched, {k}
/// offline, {m} need sign-in, {j} could not be read." with only the parts
/// that are not zero. A computer that could not be read is never counted
/// as searched; one that is still being asked is.
pub fn summary(reach: &[(String, Reach)]) -> String {
    let n = reach.len();
    let (mut offline, mut sign_in, mut other) = (0usize, 0usize, 0usize);
    for (_, r) in reach {
        match r {
            Reach::Failed(ReachKind::Offline, _) => offline += 1,
            Reach::Failed(ReachKind::NeedsSignIn | ReachKind::HostKeyUnknown, _) => sign_in += 1,
            Reach::Failed(..) => other += 1,
            Reach::Waiting | Reach::Connecting | Reach::Ready(_) | Reach::KeyChanged(..) => {}
        }
    }
    let read = n - offline - sign_in - other;
    let noun = if n == 1 { "computer" } else { "computers" };
    let mut s = if read == n {
        format!("{n} {noun} searched")
    } else {
        format!("{read} of {n} {noun} searched")
    };
    if offline > 0 {
        s.push_str(&format!(", {offline} offline"));
    }
    match sign_in {
        0 => {}
        1 => s.push_str(", 1 needs sign-in"),
        m => s.push_str(&format!(", {m} need sign-in")),
    }
    if other > 0 {
        s.push_str(&format!(", {other} could not be read"));
    }
    s.push('.');
    s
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
            clock: Box::new(SystemClock::default()),
            directory: Directory::default(),
            directory_at: None,
            learned: BTreeMap::new(),
            learned_read: BTreeSet::new(),
            failures: HashMap::new(),
            rest: Rest::default(),
            rest_ms: REST_MS,
            order: Vec::new(),
        }
    }

    /// The clock of its waits (the rest before contacting hosts, the
    /// memory of failures, idle channels). Tests drive it.
    pub fn set_clock(&mut self, c: Box<dyn Clock>) {
        self.clock = c;
    }

    /// How long a scope rests before new hosts are contacted ([`REST_MS`];
    /// a caller whose scope is not typed, the command line, sets 0).
    pub fn set_rest_ms(&mut self, ms: u64) {
        self.rest_ms = ms;
    }

    fn now(&self) -> u64 {
        u64::try_from(self.clock.mono().as_millis()).unwrap_or(u64::MAX)
    }

    /// The reader thread of this instance's own log.
    pub fn set_reader(&mut self, r: Arc<Reader>) {
        self.reader = Some(r);
    }

    /// This instance's public key (hex), for its own details.
    pub fn set_local_key(&mut self, key: Option<&str>) {
        self.local_key = key.and_then(chain::unhex::<32>);
    }

    /// The SSH Manager's host list (a caller without a plugin host reads it
    /// with [`directory::read_file`]).
    pub fn set_directory(&mut self, d: Directory) {
        self.directory = d;
        self.directory_at = Some(self.now());
    }

    /// The host list as last read.
    pub fn directory(&self) -> &Directory {
        &self.directory
    }

    /// Reads the SSH Manager's published host list through `shares.read`,
    /// at most once in [`DIRECTORY_EVERY_MS`] (call it when a search
    /// starts); whether it changed. The SSH Manager switched off gives an
    /// empty list with [`directory::NOTE_MANAGER_OFF`], a list it has not
    /// written yet an empty one, anything else that fails
    /// [`directory::NOTE_UNREADABLE`].
    pub fn refresh_directory<H: Host + ?Sized>(&mut self, host: &mut H) -> bool {
        let now = self.now();
        if self
            .directory_at
            .is_some_and(|t| now.saturating_sub(t) < DIRECTORY_EVERY_MS)
        {
            return false;
        }
        self.directory_at = Some(now);
        let args = (
            directory::SSH_MANAGER.to_owned(),
            directory::SHARE.to_owned(),
        )
            .to_bytes();
        let d = match call::<H, rh::SharesReadResult>(host, rh::names::SHARES_READ, &args) {
            Ok(Ok(Bytes(b))) => Directory::parse(&b),
            Ok(Err(WitError::Unsupported(m))) if m == "unavailable" => {
                Directory::with_note(directory::NOTE_MANAGER_OFF)
            }
            Ok(Err(WitError::Gone)) => Directory::default(),
            _ => Directory::with_note(directory::NOTE_UNREADABLE),
        };
        let changed = d != self.directory;
        self.directory = d;
        changed
    }

    /// The machine names hosts of the list gave earlier (alias → name), for
    /// [`crate::scope::resolve`].
    pub fn learned_names(&mut self) -> BTreeMap<String, String> {
        let aliases: Vec<String> = self
            .directory
            .hosts
            .iter()
            .map(|h| h.alias.clone())
            .filter(|a| !self.learned_read.contains(a))
            .collect();
        for a in aliases {
            if let Some(n) = read_learned(&self.data, &a) {
                self.learned.insert(a.clone(), n);
            }
            self.learned_read.insert(a);
        }
        self.learned.clone()
    }

    /// Bytes of answers kept for `source`.
    pub fn cached_bytes(&self, source: &str) -> usize {
        self.cache.bytes_of(source)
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

    /// Adds a host by SSH alias and starts reading it (quietly), for the
    /// search that names it (`on:<alias>`).
    pub fn add_host<H: Host + ?Sized>(&mut self, host: &mut H, alias: &str) -> Result<(), String> {
        if !alias_ok(alias) {
            return Err("This is not an SSH alias.".to_owned());
        }
        let id = host_id(alias);
        if let Some(r) = self.remotes.get_mut(&id) {
            r.kept = true;
            return Ok(());
        }
        if self.remotes.len() > MAX_SCOPE_HOSTS {
            return Err("Too many hosts are listed; remove one first.".to_owned());
        }
        self.failures.remove(alias);
        let mut r = Remote::new(Some(alias.to_owned()));
        r.kept = true;
        self.remotes.insert(id.clone(), r);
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

    /// The person's own sign-in: opens the interactive connection to
    /// `alias` (`channels3.open-host`: ssh may ask for a password in the
    /// window). The only way this API opens one; the quiet searches that
    /// follow use the connection while it lasts.
    pub fn sign_in<H: Host + ?Sized>(&mut self, host: &mut H, alias: &str) -> Result<(), String> {
        if !alias_ok(alias) {
            return Err("This is not an SSH alias.".to_owned());
        }
        let id = host_id(alias);
        self.failures.remove(alias);
        self.cache.forget(&id);
        let now = self.now();
        let old = {
            let r = self
                .remotes
                .entry(id.clone())
                .or_insert_with(|| Remote::new(Some(alias.to_owned())));
            r.kept = true;
            r.hello = None;
            r.open.clear();
            r.state = SourceState::Connecting;
            r.chan.take()
        };
        if let Some(c) = old {
            let _ = host.call(
                crabitty_plugin_rpc::remote::names::CHANNELS_CLOSE,
                &(c,).to_bytes(),
            );
        }
        let args = (
            Some(alias.to_owned()),
            PLUGIN_ID.to_owned(),
            proto::CHANNEL.to_owned(),
        )
            .to_bytes();
        let got = call::<H, Result<u64, WitError>>(
            host,
            crabitty_plugin_rpc::capture::names::OPEN_HOST,
            &args,
        );
        self.changed = true;
        let Some(r) = self.remotes.get_mut(&id) else {
            return Err("This host is not listed.".to_owned());
        };
        match got {
            Ok(Ok(c)) => {
                r.chan = Some(c);
                r.signed_in = true;
                r.dialed_at = Some(now);
                r.last_asked = now;
                Ok(())
            }
            Ok(Err(e)) => {
                let s = failure_state(Some(alias), &e.to_string());
                r.state = s.clone();
                Err(match s {
                    SourceState::Failed(s) => s,
                    _ => format!("{} could not be read.", r.label()),
                })
            }
            Err(e) => {
                let s = query::clean(&e, 256);
                r.state = SourceState::Failed(s.clone());
                Err(s)
            }
        }
    }

    /// "Try again": forgets why `alias` could not be read, so the next
    /// search contacts it again.
    pub fn try_again(&mut self, alias: &str) {
        self.failures.remove(alias);
        let id = host_id(alias);
        if let Some(r) = self.remotes.get_mut(&id)
            && matches!(r.state, SourceState::Failed(_))
        {
            r.state = SourceState::Connecting;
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
    /// channels close (hosts stay listed; why a host could not be read is
    /// still remembered for its time).
    pub fn close<H: Host + ?Sized>(&mut self, host: &mut H) {
        self.cache.clear();
        self.searches.clear();
        self.rest = Rest::default();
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
            r.signed_in = false;
            r.state = SourceState::Connecting;
        }
        for l in self.locals.drain(..) {
            if let Some(rd) = &self.reader {
                rd.cancel(l.ticket);
            }
        }
    }

    /// Why `alias` could not be read, while that is remembered; an expired
    /// memory is forgotten (the host may be contacted again).
    fn remembered(&mut self, alias: &str) -> Option<Failure> {
        let now = self.now();
        match self.failures.get(alias) {
            Some(f) if now.saturating_sub(f.at) < FAILURE_MEMORY_MS => Some(f.clone()),
            Some(_) => {
                self.failures.remove(alias);
                // Answers that said why are forgotten with it.
                self.cache.forget(&host_id(alias));
                if let Some(r) = self.remotes.get_mut(&host_id(alias))
                    && matches!(r.state, SourceState::Failed(_))
                {
                    r.state = SourceState::Connecting;
                }
                None
            }
            None => None,
        }
    }

    fn remember(&mut self, alias: &str, kind: ReachKind, sentence: String) {
        let at = self.now();
        self.failures
            .insert(alias.to_owned(), Failure { at, kind, sentence });
        while self.failures.len() > MAX_FAILURES {
            let Some(oldest) = self
                .failures
                .iter()
                .min_by_key(|(_, f)| f.at)
                .map(|(a, _)| a.clone())
            else {
                break;
            };
            self.failures.remove(&oldest);
        }
    }

    fn connect<H: Host + ?Sized>(&mut self, host: &mut H, id: &str) {
        let now = self.now();
        let Some(r) = self.remotes.get_mut(id) else {
            return;
        };
        if r.chan.is_some() {
            return;
        }
        let product = crabitty_brand::PRODUCT_NAME;
        let Some(alias) = r.alias.clone() else {
            // This computer's own session daemon: no ssh, nothing to ask.
            let args = (
                None::<String>,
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
                Ok(Err(e)) => r.state = failure_state(None, &e.to_string()),
                Err(e) => {
                    r.state = SourceState::Failed(if e.contains("unknown function") {
                        format!("This {product} cannot read other logs yet.")
                    } else {
                        query::clean(&e, 256)
                    });
                }
            }
            return;
        };
        // A host: quietly, never with a password window.
        let args = (
            alias.clone(),
            PLUGIN_ID.to_owned(),
            proto::CHANNEL.to_owned(),
            QUIET_TIMEOUT_MS,
        )
            .to_bytes();
        let failed = match call::<H, rh::OpenHostQuietResult>(
            host,
            rh::names::OPEN_HOST_QUIET,
            &args,
        ) {
            Ok(Ok(c)) => {
                r.chan = Some(c);
                r.state = SourceState::Connecting;
                r.dialed_at = Some(now);
                None
            }
            Ok(Err(e)) => {
                let d = e.to_string();
                let s = match failure_state(Some(&alias), &d) {
                    SourceState::Failed(s) => s,
                    _ => format!("{} could not be read.", r.label()),
                };
                Some((kind_of_detail(&d), s))
            }
            Err(e) => Some((
                ReachKind::Other,
                if e.contains("unknown function") {
                    format!(
                        "This {product} cannot read other computers' logs without a password prompt yet."
                    )
                } else {
                    query::clean(&e, 256)
                },
            )),
        };
        if let Some((kind, s)) = failed {
            r.state = SourceState::Failed(s.clone());
            r.waiting.clear();
            self.remember(&alias, kind, s);
            self.changed = true;
        }
    }

    /// Hosts being contacted, and hosts with a channel.
    fn counts(&self) -> (usize, usize) {
        let mut dialing = 0;
        let mut open = 0;
        for r in self.remotes.values() {
            if r.alias.is_some() && r.chan.is_some() {
                open += 1;
                if r.hello.is_none() {
                    dialing += 1;
                }
            }
        }
        (dialing, open)
    }

    /// Closes a host's channel (its answers stay kept).
    fn close_channel<H: Host + ?Sized>(&mut self, host: &mut H, id: &str) {
        let Some(r) = self.remotes.get_mut(id) else {
            return;
        };
        if let Some(c) = r.chan.take() {
            let _ = host.call(
                crabitty_plugin_rpc::remote::names::CHANNELS_CLOSE,
                &(c,).to_bytes(),
            );
        }
        r.hello = None;
        r.signed_in = false;
        r.dialed_at = None;
        if !matches!(r.state, SourceState::Failed(_)) {
            r.state = SourceState::Connecting;
        }
    }

    /// Makes room for one more channel: closes the least recently asked
    /// idle host (one the current scope does not name first, a sign-in's
    /// channel last); whether one was closed.
    fn close_idle_one<H: Host + ?Sized>(&mut self, host: &mut H) -> bool {
        let scope: BTreeSet<&String> = self.order.iter().collect();
        let pick = self
            .remotes
            .iter()
            .filter(|(_, r)| r.idle())
            .min_by_key(|(_, r)| {
                (
                    r.signed_in,
                    r.alias.as_ref().is_some_and(|a| scope.contains(a)),
                    r.last_asked,
                )
            })
            .map(|(id, _)| id.clone());
        match pick {
            Some(id) => {
                self.close_channel(host, &id);
                true
            }
            None => false,
        }
    }

    /// Contacts hosts that have questions waiting, within the budgets: at
    /// most [`DIAL_CONCURRENCY`] contacts in progress and
    /// [`MAX_OPEN_HOSTS`] channels; the current scope's hosts only once it
    /// has rested; never a host whose failure is remembered.
    fn dial_some<H: Host + ?Sized>(&mut self, host: &mut H) {
        let now = self.now();
        let rested = self.rest.fired || now.saturating_sub(self.rest.since) >= self.rest_ms;
        let mut ids: Vec<String> = self.order.iter().map(|a| host_id(a)).collect();
        let listed: BTreeSet<String> = ids.iter().cloned().collect();
        ids.extend(
            self.remotes
                .iter()
                .filter(|(id, r)| r.alias.is_some() && !listed.contains(*id))
                .map(|(id, _)| id.clone()),
        );
        for id in ids {
            let Some(r) = self.remotes.get(&id) else {
                continue;
            };
            let Some(alias) = r.alias.clone() else {
                continue;
            };
            if r.chan.is_some() || r.waiting.is_empty() {
                continue;
            }
            if !rested && self.rest.hosts.contains(&alias) {
                continue;
            }
            if self.remembered(&alias).is_some() {
                if let Some(r) = self.remotes.get_mut(&id) {
                    r.waiting.clear();
                }
                continue;
            }
            let (dialing, open) = self.counts();
            if dialing >= DIAL_CONCURRENCY {
                break;
            }
            if open >= MAX_OPEN_HOSTS && !self.close_idle_one(host) {
                break;
            }
            self.connect(host, &id);
        }
    }

    /// Whether a channel is one this API opened.
    pub fn owns(&self, chan: u64) -> bool {
        self.remotes.values().any(|r| r.chan == Some(chan))
    }

    /// The key an answer is kept and an asked question is found by. Op 2's
    /// body carries no names (a host never gets them), but the names decide
    /// the rows of this computer's logs: they lead the key, or a search
    /// narrowed to a group and the same search without it would share one
    /// answer.
    fn key_of(source: &str, req: &Request) -> Key {
        let mut k = Vec::new();
        if let Request::Search { filter, .. } = req {
            filter.hosts.encode(&mut k);
            filter.via.encode(&mut k);
            filter.group.encode(&mut k);
        }
        k.extend(proto::encode_request(0, req));
        (source.to_owned(), k)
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
        let Some(alias) = self.remotes.get(source).map(|r| r.alias.clone()) else {
            return Got::Ready(Done::Failed("This source is not listed.".into()));
        };
        if let Some(a) = &alias
            && let Some(f) = self.remembered(a)
        {
            return Got::Ready(Done::Failed(f.sentence));
        }
        let now = self.now();
        let Some(r) = self.remotes.get_mut(source) else {
            return Got::Ready(Done::Failed("This source is not listed.".into()));
        };
        r.last_asked = now;
        match &r.state {
            SourceState::Failed(s) => return Got::Ready(Done::Failed(s.clone())),
            SourceState::NotRunning => return Got::Ready(Done::Failed(String::new())),
            _ => {}
        }
        if r.open.values().any(|o| o.key == key) || r.waiting.iter().any(|(k, _)| *k == key) {
            return Got::Loading;
        }
        if r.waiting.len() >= MAX_WAITING {
            r.waiting.pop_front();
        }
        r.waiting.push_back((key, req));
        if r.chan.is_none() {
            if alias.is_some() {
                self.dial_some(host);
            } else {
                self.connect(host, source);
            }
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
        let (Some(chan), Some(hello)) = (r.chan, r.hello.as_ref()) else {
            return;
        };
        // What this computer's own session daemon can answer with the
        // connection facts; a host never gets the names (op 2 has none).
        let service = r.alias.is_none();
        let can = |w: &str| service && hello.can.iter().any(|c| c == w);
        let (search_in, details_via, timeline_via, parents) = (
            can(proto::can::SEARCH_IN),
            can(proto::can::DETAILS_VIA),
            can(proto::can::TIMELINE_VIA),
            can(proto::can::PARENTS),
        );
        // Ops 11 to 13 also ask for the command each row ran inside when
        // the daemon says it can answer that (an older one is asked as
        // before).
        let ask = |w: Request| -> Request {
            if parents {
                Request::Parents(Box::new(w))
            } else {
                w
            }
        };
        while r.open.len() < proto::MAX_OPEN {
            let Some((key, req)) = r.waiting.front().cloned() else {
                break;
            };
            let (wire, here) = match req {
                Request::Search {
                    filter,
                    cursor,
                    limit,
                } if search_in => (
                    ask(Request::SearchIn {
                        filter,
                        cursor,
                        limit,
                    }),
                    None,
                ),
                Request::Search {
                    filter,
                    cursor,
                    limit,
                } => {
                    let narrow =
                        !filter.hosts.is_empty() || filter.via.is_some() || filter.group.is_some();
                    let here = (service && narrow).then(|| filter.clone());
                    (
                        Request::Search {
                            filter,
                            cursor,
                            limit,
                        },
                        here,
                    )
                }
                Request::Details(row) if details_via => (ask(Request::DetailsVia(row)), None),
                Request::Timeline {
                    run,
                    pane,
                    at,
                    before,
                    after,
                } if timeline_via => (
                    ask(Request::TimelineVia {
                        run,
                        pane,
                        at,
                        before,
                        after,
                    }),
                    None,
                ),
                other => (other, None),
            };
            r.next_id = r.next_id.wrapping_add(1).max(1);
            let id = r.next_id;
            let m = proto::encode_request(id, &wire);
            match call::<H, Result<(), WitError>>(
                host,
                crabitty_plugin_rpc::remote::names::CHANNELS_SEND,
                &(chan, Bytes(m)).to_bytes(),
            ) {
                Ok(Ok(())) => {
                    r.waiting.pop_front();
                    r.open.insert(id, Open { key, here });
                }
                // `limited`, or anything else: on the next tick.
                _ => break,
            }
        }
    }

    /// Sends what waits and retries what the channels refused for now,
    /// contacts the hosts whose turn it is, closes channels idle for
    /// [`IDLE_CLOSE_MS`]; whether an answer arrived since the last call
    /// (the view asks again).
    pub fn pump<H: Host + ?Sized>(&mut self, host: &mut H) -> bool {
        let now = self.now();
        if !self.rest.fired
            && !self.rest.hosts.is_empty()
            && now.saturating_sub(self.rest.since) >= self.rest_ms
        {
            // The scope rested: the view asks again and the hosts are
            // contacted.
            self.rest.fired = true;
            self.changed = true;
        }
        let idle: Vec<String> = self
            .remotes
            .iter()
            .filter(|(_, r)| r.idle() && now.saturating_sub(r.last_asked) >= IDLE_CLOSE_MS)
            .map(|(id, _)| id.clone())
            .collect();
        for id in idle {
            self.close_channel(host, &id);
        }
        self.dial_some(host);
        let ids: Vec<String> = self.remotes.keys().cloned().collect();
        for id in ids {
            self.send_waiting(host, &id);
        }
        std::mem::take(&mut self.changed)
    }

    /// Questions out or waiting, hosts waiting for their turn, a scope
    /// resting (the service keeps its fast timer while there are some).
    pub fn busy(&self) -> bool {
        !self.locals.is_empty()
            || (!self.rest.fired && !self.rest.hosts.is_empty())
            || self.remotes.values().any(|r| {
                !r.open.is_empty()
                    || (!r.waiting.is_empty()
                        && (r.chan.is_some()
                            || (r.alias.is_some() && !matches!(r.state, SourceState::Failed(_)))))
            })
    }

    /// A channel to a host is open (the service keeps a slow timer, so an
    /// idle one is closed after [`IDLE_CLOSE_MS`]).
    pub fn hosts_open(&self) -> bool {
        self.remotes
            .values()
            .any(|r| r.alias.is_some() && r.chan.is_some())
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
                remote: d.remote.map(|f| f.line),
                parent: d.row.parent,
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

    /// The reader thread's answers to this API, taken here: for a caller
    /// whose reader serves nobody else (no [`proto::Server`] shares it, as
    /// in [`crate::drive`]); answers to a server's tickets are dropped.
    /// Whether one arrived.
    pub fn take_local(&mut self) -> bool {
        let Some(r) = self.reader.clone() else {
            return false;
        };
        let mut any = false;
        for (t, a) in r.take() {
            if t & proto::SERVER_TICKET == 0 {
                self.on_local_answer(t, a);
                any = true;
            }
        }
        any
    }

    /// A channel event; `false` when the channel is not this API's.
    pub fn on_channel<H: Host + ?Sized>(&mut self, host: &mut H, e: &ChannelEvent) -> bool {
        let chan = match e {
            ChannelEvent::Opened(o) => o.chan,
            ChannelEvent::Data(c, _) | ChannelEvent::Closed(c, _) => *c,
        };
        let Some((id, is_host)) = self
            .remotes
            .iter()
            .find(|(_, r)| r.chan == Some(chan))
            .map(|(k, r)| (k.clone(), r.alias.is_some()))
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
                // Why, as a kind (a host program of this version says it);
                // the sentence of older ones stays the fallback.
                let kind = if is_host {
                    call::<H, rh::CloseKindResult>(host, rh::names::CLOSE_KIND, &(chan,).to_bytes())
                        .ok()
                        .flatten()
                } else {
                    None
                };
                let detail = call::<H, Option<String>>(
                    host,
                    crabitty_plugin_rpc::capture::names::CLOSE_DETAIL,
                    &(chan,).to_bytes(),
                )
                .ok()
                .flatten();
                self.lost(&id, *why, detail.as_deref(), kind);
            }
        }
        self.changed = true;
        true
    }

    fn lost(&mut self, id: &str, why: CloseReason, detail: Option<&str>, kind: Option<ReachKind>) {
        let now = self.now();
        let Some(r) = self.remotes.get_mut(id) else {
            return;
        };
        r.chan = None;
        r.signed_in = false;
        let waited = r.dialed_at.take().map_or(0, |t| now.saturating_sub(t));
        let state = match (kind, &r.alias) {
            (Some(k), Some(a)) => SourceState::Failed(reach_sentence(k, a, waited)),
            _ => match detail {
                Some(d) => failure_state(r.alias.as_deref(), d),
                None => match (&r.state, why) {
                    // Closed by the server after it said why (its sentence
                    // is the state already).
                    (SourceState::Failed(_), _) => r.state.clone(),
                    (_, CloseReason::Normal) if r.hello.is_some() => SourceState::Connecting,
                    _ => failure_state(r.alias.as_deref(), ""),
                },
            },
        };
        let sentence = match &state {
            SourceState::Failed(s) => s.clone(),
            SourceState::NotRunning => String::new(),
            _ => format!("The connection to {} closed.", r.label()),
        };
        let keys: Vec<Key> = r.open.drain().map(|(_, o)| o.key).collect();
        r.hello = None;
        r.state = state;
        let remember = match (&r.alias, &r.state) {
            (Some(a), SourceState::Failed(s)) => {
                r.waiting.clear();
                let k = kind.unwrap_or_else(|| detail.map_or(ReachKind::Other, kind_of_detail));
                Some((a.clone(), k, s.clone()))
            }
            _ => None,
        };
        for k in keys {
            self.cache.put(k, Done::Failed(sentence.clone()));
        }
        if let Some((a, k, s)) = remember {
            self.remember(&a, k, s);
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
                self.lost(&id, CloseReason::Normal, None, None);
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
        let Some(open) = r.open.remove(&rid) else {
            // An answer to nothing this side asked: ignored.
            return;
        };
        if matches!(reply, Reply::Error(Code::Busy | Code::Cancelled, _)) {
            // Not an answer: the view asks again.
            self.send_waiting(host, id);
            return;
        }
        // What this terminal knew about a connection never comes from a
        // host: only this computer's own session daemon says it.
        let is_host = r.alias.is_some();
        let row = |mut x: Row| {
            if is_host {
                x.via = None;
                x.parent = None;
            }
            clean_row(x)
        };
        let d = match reply.unwrapped() {
            // `unwrapped` leaves none inside another.
            Reply::Parents(_) => Done::Failed("The answer could not be read.".to_owned()),
            Reply::Hits(mut h) | Reply::HitsVia(mut h) => {
                h.rows = h.rows.into_iter().map(row).collect();
                h.note = h.note.map(|n| query::clean(&n, 256));
                if let Some(f) = &open.here {
                    h.rows.retain(|x| names_match(f, x));
                    h.note = Some(match h.note {
                        Some(n) => format!("{n} {NOTE_FILTERED_HERE}"),
                        None => NOTE_FILTERED_HERE.to_owned(),
                    });
                }
                Done::Hits(h)
            }
            Reply::Timeline(mut t) | Reply::TimelineVia(mut t) => {
                t.rows = t.rows.into_iter().map(row).collect();
                Done::Timeline(t)
            }
            Reply::Details(mut d) | Reply::DetailsVia(mut d) => {
                if is_host {
                    d.remote = None;
                    d.parent = None;
                }
                Done::Details(d)
            }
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
        self.cache.put(open.key, d);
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
        // The machine name a host gives, kept to match this computer's
        // records of commands that ran there.
        let learned = match (&r.alias, h.machine.as_deref()) {
            (Some(a), Some(m)) => {
                let m = query::clean(m.trim(), 255);
                (!m.is_empty()).then(|| (a.clone(), m))
            }
            _ => None,
        };
        r.hello = Some(h);
        if let Some((a, m)) = learned
            && self.learned.get(&a) != Some(&m)
        {
            let _ = write_learned(&self.data, &a, &m);
            self.learned.insert(a.clone(), m);
            self.learned_read.insert(a);
        }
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
            None => "the session daemon's".to_owned(),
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
        let parts = sources
            .iter()
            .take(MAX_SCOPE_HOSTS + 2)
            .map(|s| (s.clone(), filter.clone()))
            .collect();
        self.run_search(host, parts, cursor, limit).0
    }

    /// A page of a search over a scope ([`crate::scope::resolve`]), newest
    /// first: this computer's logs with the scope's names, the scope's
    /// remote computers without them (the names never leave this
    /// computer). Rows of this computer never wait for a host; each host's
    /// rows merge in as they arrive (`pending`, ask again with the same
    /// cursor). The page says how each remote computer stands, sums it up,
    /// and folds a row of this computer into the host's own row of the
    /// same command.
    pub fn search_scope<H: Host + ?Sized>(
        &mut self,
        host: &mut H,
        scope: &Scope,
        filter: &Filter,
        cursor: Option<&str>,
        limit: usize,
    ) -> SearchPage {
        let now = self.now();
        let mut remote: Vec<String> = Vec::new();
        let mut seen = BTreeSet::new();
        for a in &scope.remote {
            if remote.len() < MAX_SCOPE_HOSTS && alias_ok(a) && seen.insert(a.clone()) {
                remote.push(a.clone());
            }
        }
        if remote != self.rest.hosts {
            self.rest = Rest {
                hosts: remote.clone(),
                since: now,
                fired: false,
            };
        }
        self.order.clone_from(&remote);
        let wanted: BTreeSet<String> = remote.iter().map(|a| host_id(a)).collect();
        // Hosts no scope names any more, with nothing open: dropped (their
        // pins and answers stay).
        let gone: Vec<String> = self
            .remotes
            .iter()
            .filter(|(id, r)| {
                r.alias.is_some()
                    && !r.kept
                    && r.chan.is_none()
                    && r.open.is_empty()
                    && !wanted.contains(*id)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in gone {
            self.remotes.remove(&id);
        }
        for a in &remote {
            self.remotes
                .entry(host_id(a))
                .or_insert_with(|| Remote::new(Some(a.clone())));
        }
        let mut local_filter = filter.clone();
        if !scope.hosts_filter.is_empty() {
            local_filter.hosts.clone_from(&scope.hosts_filter);
        }
        let mut host_filter = filter.clone();
        host_filter.hosts.clear();
        host_filter.via = None;
        host_filter.group = None;
        let mut parts: Vec<(String, Filter)> = scope
            .local
            .iter()
            .map(|l| (l.id().to_owned(), local_filter.clone()))
            .collect();
        parts.extend(remote.iter().map(|a| (host_id(a), host_filter.clone())));
        let (mut page, got) = self.run_search(host, parts, cursor, limit);
        self.dial_some(host);
        self.fold(&mut page);
        page.reach = remote
            .iter()
            .map(|a| {
                let n = got.get(&host_id(a)).copied().unwrap_or(0);
                (a.clone(), self.reach_of(a, n))
            })
            .collect();
        if !remote.is_empty() {
            page.summary = Some(summary(&page.reach));
        }
        page
    }

    /// How host `alias` stands, with `rows` fetched for this search.
    fn reach_of(&self, alias: &str, rows: usize) -> Reach {
        let now = self.now();
        if let Some(f) = self.failures.get(alias)
            && now.saturating_sub(f.at) < FAILURE_MEMORY_MS
        {
            return Reach::Failed(f.kind, f.sentence.clone());
        }
        let Some(r) = self.remotes.get(&host_id(alias)) else {
            return Reach::Waiting;
        };
        match &r.state {
            SourceState::Failed(s) => Reach::Failed(ReachKind::Other, s.clone()),
            SourceState::KeyChanged(s) => Reach::KeyChanged(rows, s.clone()),
            _ if r.hello.is_some() => Reach::Ready(rows),
            _ if r.chan.is_some() => Reach::Connecting,
            _ => Reach::Waiting,
        }
    }

    /// Every name host `alias` is known by, in lower case (its alias, the
    /// list's names, the machine name it gave).
    fn names_of(&self, alias: &str) -> BTreeSet<String> {
        let mut n = BTreeSet::new();
        n.insert(alias.to_lowercase());
        if let Some(h) = self.directory.get(alias) {
            n.extend(h.names.iter().map(|x| x.to_lowercase()));
        }
        if let Some(m) = self.learned.get(alias) {
            n.insert(m.to_lowercase());
        }
        n
    }

    /// Folds a row of this computer into a host's own row of the same
    /// command: only a row this terminal recorded for that host (its
    /// connection's alias, or a host name the host is known by), with the
    /// same command, exit status and folder, started at most
    /// [`FOLD_WINDOW_MS`] apart. One row each; a row without such a twin
    /// is never dropped.
    fn fold(&self, page: &mut SearchPage) {
        let mut dropped: BTreeSet<usize> = BTreeSet::new();
        let mut folds: Vec<(usize, String, String)> = Vec::new();
        let clean_cmd = |r: &Row| {
            r.command
                .as_deref()
                .map(|c| query::clean(c, crate::index::MAX_COMMAND))
        };
        for (i, (src, row)) in page.rows.iter().enumerate() {
            let Some(alias) = src.strip_prefix("host:") else {
                continue;
            };
            let Some(cmd) = clean_cmd(row) else {
                continue;
            };
            let names = self.names_of(alias);
            let twin = page.rows.iter().enumerate().find(|(j, (lsrc, l))| {
                (lsrc == LOCAL || lsrc == SERVICE)
                    && !dropped.contains(j)
                    && (l
                        .via
                        .as_ref()
                        .is_some_and(|v| v.alias.eq_ignore_ascii_case(alias))
                        || l.host
                            .as_ref()
                            .is_some_and(|h| names.contains(&h.to_lowercase())))
                    && clean_cmd(l).as_deref() == Some(cmd.as_str())
                    && l.exit == row.exit
                    && l.cwd == row.cwd
                    && l.at.abs_diff(row.at) <= FOLD_WINDOW_MS
            });
            if let Some((j, (lsrc, l))) = twin {
                dropped.insert(j);
                folds.push((i, lsrc.clone(), l.id.clone()));
            }
        }
        if dropped.is_empty() {
            return;
        }
        let mut index = Vec::with_capacity(page.rows.len());
        let mut rows = Vec::with_capacity(page.rows.len());
        for (k, item) in std::mem::take(&mut page.rows).into_iter().enumerate() {
            if dropped.contains(&k) {
                index.push(None);
            } else {
                index.push(Some(rows.len()));
                rows.push(item);
            }
        }
        page.rows = rows;
        page.folded = folds
            .into_iter()
            .filter_map(|(i, source, id)| index[i].map(|row| Folded { row, source, id }))
            .collect();
    }

    /// The search itself: each part with its own filter; a host's part is
    /// asked [`REMOTE_FIRST_PAGE`] page at a time until its rows are
    /// reached. With the rows fetched per part.
    fn run_search<H: Host + ?Sized>(
        &mut self,
        host: &mut H,
        parts: Vec<(String, Filter)>,
        cursor: Option<&str>,
        limit: usize,
    ) -> (SearchPage, BTreeMap<String, usize>) {
        let limit = limit.clamp(1, query::MAX_LIMIT);
        let filters: BTreeMap<String, Filter> =
            parts.into_iter().map(|(s, f)| (s, f.bounded())).collect();
        let mut note = None;
        let snap = cursor
            .and_then(|c| c.strip_prefix('q'))
            .and_then(|n| n.parse::<u64>().ok())
            .and_then(|n| self.searches.iter().find(|(k, _)| *k == n))
            .map(|(_, s)| s.clone());
        let mut snap = match snap {
            Some(s) if s.filters == filters => s,
            other => {
                if cursor.is_some() && other.is_none() {
                    note = Some(NOTE_RESTARTED.to_owned());
                }
                Snapshot {
                    parts: filters
                        .keys()
                        .map(|s| (s.clone(), Part::default()))
                        .collect(),
                    filters: filters.clone(),
                    limit,
                }
            }
        };
        // Fill each part from the answers known; ask what is missing.
        let mut states: BTreeMap<String, PartState> = BTreeMap::new();
        let names: Vec<String> = snap.parts.keys().cloned().collect();
        for name in names {
            let filter = snap.filters.get(&name).cloned().unwrap_or_default();
            let is_host = name.starts_with("host:");
            let mut fetched = 0usize;
            let mut st = PartState::Done;
            loop {
                let part = &snap.parts[&name];
                if part.done || part.buf.len() >= limit {
                    break;
                }
                if is_host && fetched >= REMOTE_FIRST_PAGE && !part.buf.is_empty() {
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
                        part.got += h.rows.len();
                        part.buf.extend(h.rows.iter().cloned());
                        part.done = h.done || h.next.is_none();
                        part.cursor = h.next.clone();
                        fetched += 1;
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
        let got: BTreeMap<String, usize> =
            snap.parts.iter().map(|(n, p)| (n.clone(), p.got)).collect();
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
        (
            SearchPage {
                rows,
                next,
                parts: states.into_iter().collect(),
                pending,
                note,
                ..SearchPage::default()
            },
            got,
        )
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
        Done::Failed(s) if s.is_empty() => "The session daemon is not running.".into(),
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
        }
        | Request::SearchIn {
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
        }
        | Request::TimelineVia {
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
        Request::Details(row) | Request::DetailsVia(row) => Ask::Details { row },
        Request::Output { row, from, max } => Ask::Output {
            row,
            from,
            max: max as usize,
        },
        Request::Panes { from, to } => Ask::Panes { from, to },
        Request::Verify => Ask::Verify,
        Request::Parents(inner) => return ask_of(*inner),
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
    // The connection this terminal knew, when the answer carries one and
    // it names this record's run, pane and command.
    let remote = d
        .remote
        .as_deref()
        .and_then(RemoteFact::from_line)
        .filter(|f| {
            f.remote.run == rec.str("run").unwrap_or("")
                && Some(f.remote.pane) == rec.u64("pane")
                && f.remote.cmd == rec.u64("cmd").unwrap_or(0)
        });
    let mut row = Row::from_record(d.id.clone(), &rec, false);
    row.via = remote.as_ref().map(|f| RowVia::of(&f.remote.via));
    row.parent.clone_from(&d.parent);
    let row = clean_row(row);
    let mut fields = query::fields_with(&rec, remote.as_ref().map(|f| &f.remote));
    // The command it ran inside, for the tab's Details and `history show`.
    if let Some(p) = &row.parent {
        fields.push((
            crate::history::RAN_INSIDE.to_owned(),
            crabitty_plugin_rpc::views::FieldValue::Text(p.command.as_deref().map_or_else(
                || crate::history::ANOTHER_COMMAND.to_owned(),
                |c| query::clean_chars(c, 128),
            )),
        ));
    }
    Ok(DetailsView {
        fields,
        row,
        seq: rec.seq,
        verdict_text: verdict_text(&verdict, owner),
        verdict,
    })
}

// ------------------------------------------------- the service's part

/// The service's timer while questions are out (the host's shortest).
pub const FAST_TIMER_MS: u32 = 100;
/// The service's timer while a channel to a host is open and nothing is
/// out (an idle channel is closed after [`IDLE_CLOSE_MS`]).
pub const SLOW_TIMER_MS: u32 = 30_000;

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
    slow: Option<u64>,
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
            slow: None,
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

    /// Whether `guest.on-timer`'s argument is one of this side's timers
    /// (the fast one, or the slow one that closes idle channels to hosts;
    /// both go to [`Audit::tick`]).
    pub fn is_fast_timer(&self, args: &[u8]) -> bool {
        let t = u64::from_bytes(args).ok();
        t.is_some() && (t == self.fast || t == self.slow)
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
        // An open channel to a host with nothing out: a slow timer, so
        // the channel closes once idle for long enough.
        let slow = !busy && self.api.hosts_open();
        match (slow, self.slow) {
            (true, None) => {
                if let Ok(Ok(id)) = call::<H, Result<u64, WitError>>(
                    host,
                    "timers.start",
                    &(SLOW_TIMER_MS, true).to_bytes(),
                ) {
                    self.slow = Some(id);
                }
            }
            (false, Some(id)) => {
                let _ = host.call("timers.cancel", &(id,).to_bytes());
                self.slow = None;
            }
            _ => {}
        }
    }
}
