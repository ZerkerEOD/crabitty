//! The `audit` protocol, version 1 (PROTOCOL.md; plugins spec 29.4), and
//! the serving side of the channel in the session service.
//!
//! A message is `0x41`, the version byte, the request id (u32), an op byte
//! and the body, in the plugin RPC's value encoding. The client sends
//! requests; the server answers each with one message of at most
//! [`MAX_ANSWER`] bytes. Everything decoded is checked against the bounds
//! here on both ends: a decoder never trusts a count, a length or an id.
//! No request writes anything; opening and closing write `access` records.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use crabitty_plugin_rpc::remote::{ChannelEvent, ChannelPeer, ClientRole, CloseReason};
use crabitty_plugin_rpc::value::{Reader, Value, ValueError, Writer};

use crate::index;
use crate::pager::RowId;
use crate::query::{
    self, At, ChainVerify, ExitFilter, Filter, Hits, OutEvent, OutPage, OutSummary, PaneSummary,
    ProofState, QueryError, Row, RowKind, RowVia, Timeline, VerifySummary,
};
use crate::reader::{Answer, Ask, Ticket};
use crate::record::{Body, body2};
use crate::records::{self, RecordsPage};

/// First byte of every message.
pub const MAGIC: u8 = 0x41;
/// The protocol version this side speaks.
pub const PROTO: u8 = 1;
/// The channel's name.
pub const CHANNEL: &str = "audit";
/// Largest answer.
pub const MAX_ANSWER: usize = 48 << 10;
/// Largest request.
pub const MAX_REQUEST: usize = 8 << 10;
/// Requests open per channel.
pub const MAX_OPEN: usize = 4;
/// Malformed messages in a row that close the channel.
pub const MAX_BAD: u8 = 3;
/// Most output data asked per page.
pub const MAX_OUTPUT: usize = 48 << 10;
/// Bytes of rows in a search answer (room for the cursor, the note and
/// the framing).
pub const ROWS_BUDGET: usize = MAX_ANSWER - 2048;
/// Output data the server asks the store for (room for event framing).
pub const OUTPUT_BUDGET: usize = 32 << 10;
/// Channels served at once.
pub const MAX_CHANNELS: usize = 16;
/// Peers remembered before their `opened`.
pub const MAX_PEERS: usize = 64;
/// Versions in a `Hello`.
pub const MAX_VERSIONS: usize = 8;
/// Chains named in a `Hello`.
pub const MAX_HELLO_CHAINS: usize = 64;
/// Events in an output page.
pub const MAX_EVENTS: usize = 4096;
/// Longest excerpt (bytes).
pub const MAX_EXCERPT_BYTES: usize = 2048;
/// Longest sentence of an error.
pub const MAX_SENTENCE: usize = 512;
/// Server tickets have this bit (the local asks of the same reader do not).
pub const SERVER_TICKET: u64 = 1 << 63;
/// What `Hello` says a server can do (in its "what it can do" list).
pub mod can {
    /// Op 11 `SearchIn`.
    pub const SEARCH_IN: &str = "search-in";
    /// Op 12 `DetailsVia`.
    pub const DETAILS_VIA: &str = "details-via";
    /// Op 13 `TimelineVia`.
    pub const TIMELINE_VIA: &str = "timeline-via";
    /// Ops 11 to 13 with [`super::op::PARENTS`].
    pub const PARENTS: &str = "parents";
}

/// Ops.
pub mod op {
    /// `Hello { versions }`.
    pub const HELLO: u8 = 1;
    /// `Search`.
    pub const SEARCH: u8 = 2;
    /// `Timeline`.
    pub const TIMELINE: u8 = 3;
    /// `Details`.
    pub const DETAILS: u8 = 4;
    /// `Output`.
    pub const OUTPUT: u8 = 5;
    /// `Panes`.
    pub const PANES: u8 = 6;
    /// `Verify`.
    pub const VERIFY: u8 = 7;
    /// `Cancel { id }`.
    pub const CANCEL: u8 = 8;
    /// `Records`: a page of the record list.
    pub const RECORDS: u8 = 9;
    /// `Export`: a page of the serving log's own chain, for an export.
    pub const EXPORT: u8 = 10;
    /// `SearchIn`: a search narrowed to commands that ran on some names
    /// (only towards this computer's own session daemon); its rows say the
    /// connection this terminal opened for them.
    pub const SEARCH_IN: u8 = 11;
    /// `DetailsVia`: `Details` with the `remote` record of the command.
    pub const DETAILS_VIA: u8 = 12;
    /// `TimelineVia`: `Timeline` whose rows say their connection.
    pub const TIMELINE_VIA: u8 = 13;
    /// Ops 11 to 13 with this bit (the request and its answer): each row,
    /// and a details answer, also says the command it ran inside.
    pub const PARENTS: u8 = 0x40;
    /// An answer has the request's op with this bit.
    pub const ANSWER: u8 = 0x80;
    /// An error answer.
    pub const ERROR: u8 = 0xFF;
}

/// Error codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Code {
    /// The op is not known.
    Unsupported = 1,
    /// Four requests are open already.
    Busy = 2,
    /// The message could not be read.
    Malformed = 3,
    /// This connection may not read the log.
    Refused = 4,
    /// Cancelled (by the asker, or for a newer search).
    Cancelled = 5,
    /// The entry is not in the log (or no longer).
    Gone = 6,
    /// Anything else; the sentence says.
    Failed = 7,
}

impl Code {
    fn from_u8(b: u8) -> Option<Self> {
        Some(match b {
            1 => Self::Unsupported,
            2 => Self::Busy,
            3 => Self::Malformed,
            4 => Self::Refused,
            5 => Self::Cancelled,
            6 => Self::Gone,
            7 => Self::Failed,
            _ => return None,
        })
    }
}

/// What a server says about itself.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HelloInfo {
    /// The version it chose.
    pub proto: u8,
    /// Its plugin version.
    pub plugin_version: String,
    /// The machine's name.
    pub machine: Option<String>,
    /// The account it runs as.
    pub user: Option<String>,
    /// Its chains.
    pub chains: Vec<String>,
    /// Its audit public key (64 hex digits).
    pub public_key: Option<String>,
    /// Its newest signed record (seq, hash hex).
    pub anchor: Option<(u64, String)>,
    /// What it can do (op names).
    pub can: Vec<String>,
}

/// A request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    /// The versions the client speaks.
    Hello(Vec<u8>),
    /// A search.
    Search {
        /// Filter.
        filter: Filter,
        /// Cursor.
        cursor: Option<String>,
        /// Most rows.
        limit: u32,
    },
    /// A timeline page.
    Timeline {
        /// Run.
        run: String,
        /// Pane.
        pane: u64,
        /// Anchor.
        at: At,
        /// Rows before.
        before: u32,
        /// Rows after.
        after: u32,
    },
    /// Details.
    Details(String),
    /// Output.
    Output {
        /// Row.
        row: String,
        /// From.
        from: u64,
        /// Most bytes.
        max: u32,
    },
    /// Panes.
    Panes {
        /// From.
        from: Option<u64>,
        /// To.
        to: Option<u64>,
    },
    /// Verify.
    Verify,
    /// Cancel a request.
    Cancel(u32),
    /// A page of the record list.
    Records {
        /// The list's filter.
        filter: crate::service::Filter,
        /// Cursor.
        cursor: Option<String>,
        /// Most rows.
        limit: u32,
    },
    /// A page of the serving log's own chain, for an export.
    Export {
        /// Cursor (`None`: the start).
        cursor: Option<String>,
        /// Most bytes.
        max: u32,
    },
    /// A search with the whole filter: its names ([`Filter::hosts`]), its
    /// connection alias and group too. Only towards this computer's own
    /// session daemon; the names never go to a remote computer.
    SearchIn {
        /// Filter.
        filter: Filter,
        /// Cursor.
        cursor: Option<String>,
        /// Most rows.
        limit: u32,
    },
    /// Details with the `remote` record of the command.
    DetailsVia(String),
    /// A timeline page whose rows say their connection.
    TimelineVia {
        /// Run.
        run: String,
        /// Pane.
        pane: u64,
        /// Anchor.
        at: At,
        /// Rows before.
        before: u32,
        /// Rows after.
        after: u32,
    },
    /// `SearchIn`, `DetailsVia` or `TimelineVia` whose answer also says
    /// the command each row ran inside ([`op::PARENTS`]; only towards a
    /// session daemon that says [`can::PARENTS`]).
    Parents(Box<Request>),
}

impl Request {
    fn op(&self) -> u8 {
        match self {
            Self::Parents(inner) => inner.op() | op::PARENTS,
            Self::Hello(_) => op::HELLO,
            Self::Search { .. } => op::SEARCH,
            Self::Timeline { .. } => op::TIMELINE,
            Self::Details(_) => op::DETAILS,
            Self::Output { .. } => op::OUTPUT,
            Self::Panes { .. } => op::PANES,
            Self::Verify => op::VERIFY,
            Self::Cancel(_) => op::CANCEL,
            Self::Records { .. } => op::RECORDS,
            Self::Export { .. } => op::EXPORT,
            Self::SearchIn { .. } => op::SEARCH_IN,
            Self::DetailsVia(_) => op::DETAILS_VIA,
            Self::TimelineVia { .. } => op::TIMELINE_VIA,
        }
    }
}

/// A details answer: the proof's first line is the record; the client
/// builds what it shows from that line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WireDetails {
    /// The row id asked.
    pub id: String,
    /// The record's sequence number.
    pub seq: u64,
    /// The proof.
    pub lines: Vec<String>,
    /// How far it reaches.
    pub state: ProofState,
    /// The line of the `remote` record of the command, when this terminal
    /// opened its connection with ssh (only in a `DetailsVia` answer; the
    /// reader rebuilds it with [`query::RemoteFact::from_line`]).
    pub remote: Option<String>,
    /// The command the record's command ran inside (a local read, or a
    /// [`Reply::Parents`] answer).
    pub parent: Option<query::RowParent>,
}

/// A panes answer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PanesPage {
    /// Newest first.
    pub panes: Vec<PaneSummary>,
    /// Some did not fit.
    pub cut: bool,
}

/// An answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reply {
    /// To `Hello`.
    Hello(HelloInfo),
    /// To `Search`.
    Hits(Hits),
    /// To `Timeline`.
    Timeline(Timeline),
    /// To `Details`.
    Details(Box<WireDetails>),
    /// To `Output`.
    Output(OutPage),
    /// To `Panes`.
    Panes(PanesPage),
    /// To `Verify`.
    Verify(VerifySummary),
    /// To `Cancel`.
    Cancelled,
    /// To `Records`.
    Records(RecordsPage),
    /// To `Export`.
    Export(crate::export::ExportPart),
    /// To `SearchIn`: hits whose rows carry their connection.
    HitsVia(Hits),
    /// To `DetailsVia`.
    DetailsVia(Box<WireDetails>),
    /// To `TimelineVia`: a timeline whose rows carry their connection.
    TimelineVia(Timeline),
    /// To [`Request::Parents`]: the answer (`HitsVia`, `DetailsVia` or
    /// `TimelineVia`) whose rows, and details, also carry their parent.
    Parents(Box<Reply>),
    /// An error.
    Error(Code, String),
}

impl Reply {
    /// The answer inside [`Reply::Parents`], or this one.
    #[must_use]
    pub fn unwrapped(self) -> Self {
        match self {
            Self::Parents(inner) => *inner,
            other => other,
        }
    }

    fn op(&self) -> u8 {
        match self {
            Self::Parents(inner) => inner.op() | op::PARENTS,
            Self::Hello(_) => op::HELLO | op::ANSWER,
            Self::Hits(_) => op::SEARCH | op::ANSWER,
            Self::Timeline(_) => op::TIMELINE | op::ANSWER,
            Self::Details(_) => op::DETAILS | op::ANSWER,
            Self::Output(_) => op::OUTPUT | op::ANSWER,
            Self::Panes(_) => op::PANES | op::ANSWER,
            Self::Verify(_) => op::VERIFY | op::ANSWER,
            Self::Cancelled => op::CANCEL | op::ANSWER,
            Self::Records(_) => op::RECORDS | op::ANSWER,
            Self::Export(_) => op::EXPORT | op::ANSWER,
            Self::HitsVia(_) => op::SEARCH_IN | op::ANSWER,
            Self::DetailsVia(_) => op::DETAILS_VIA | op::ANSWER,
            Self::TimelineVia(_) => op::TIMELINE_VIA | op::ANSWER,
            Self::Error(..) => op::ERROR,
        }
    }
}

// ----------------------------------------------------------------- bounds

fn bad(m: &'static str) -> ValueError {
    ValueError(m)
}

fn s_max(r: &mut Reader<'_>, max: usize) -> Result<String, ValueError> {
    let s = r.string()?;
    if s.len() > max {
        return Err(bad("string over its bound"));
    }
    Ok(s)
}

fn os_max(r: &mut Reader<'_>, max: usize) -> Result<Option<String>, ValueError> {
    Ok(if r.option_tag()? {
        Some(s_max(r, max)?)
    } else {
        None
    })
}

fn ou(r: &mut Reader<'_>) -> Result<Option<u64>, ValueError> {
    Option::<u64>::decode(r)
}

fn list_len(r: &mut Reader<'_>, max: usize) -> Result<usize, ValueError> {
    let n = r.len(1)?;
    if n > max {
        return Err(bad("list over its bound"));
    }
    Ok(n)
}

fn row_id_ok(id: &str) -> bool {
    id.len() <= query::MAX_ROW_ID && RowId::parse(id).is_some()
}

fn run_ok(run: &str) -> bool {
    run.is_empty() || crate::runinfo::is_run_id(run)
}

fn w_os(w: &mut Vec<u8>, s: &Option<String>) {
    s.encode(w);
}

// ------------------------------------------------------------------ codec

impl Value for Filter {
    fn encode(&self, w: &mut Vec<u8>) {
        self.words.encode(w);
        w.bool(self.output);
        self.from.encode(w);
        self.to.encode(w);
        match self.exit {
            ExitFilter::Any => w.uleb(0),
            ExitFilter::Ok => w.uleb(1),
            ExitFilter::Failed => w.uleb(2),
            ExitFilter::Code(c) => {
                w.uleb(3);
                c.encode(w);
            }
        }
        for f in [
            &self.session,
            &self.window,
            &self.tab,
            &self.host,
            &self.user,
        ] {
            w_os(w, f);
        }
        self.pane.encode(w);
        w.bool(self.elevated);
        w.bool(self.running);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        let n = list_len(r, query::MAX_WORDS)?;
        let mut words = Vec::with_capacity(n);
        for _ in 0..n {
            words.push(s_max(r, query::MAX_WORD)?);
        }
        let output = r.bool()?;
        let from = ou(r)?;
        let to = ou(r)?;
        let exit = match r.case(4)? {
            0 => ExitFilter::Any,
            1 => ExitFilter::Ok,
            2 => ExitFilter::Failed,
            _ => ExitFilter::Code(r.s32()?),
        };
        let mut f = [None, None, None, None, None];
        for x in &mut f {
            *x = os_max(r, query::MAX_FIELD_FILTER)?;
        }
        let pane = if r.option_tag()? {
            let run = s_max(r, 16)?;
            if !run_ok(&run) {
                return Err(bad("bad run"));
            }
            Some((run, r.u64()?))
        } else {
            None
        };
        let [session, window, tab, host, user] = f;
        Ok(Self {
            words,
            output,
            from,
            to,
            exit,
            session,
            window,
            tab,
            host,
            user,
            pane,
            elevated: r.bool()?,
            running: r.bool()?,
            // Op 2's filter carries none of these (`SearchIn` adds them).
            hosts: Vec::new(),
            via: None,
            group: None,
        })
    }
}

/// What `SearchIn` adds after the filter of op 2: its names (list of at
/// most [`query::MAX_HOSTS`] strings of at most [`query::MAX_HOST_NAME`]
/// bytes), the connection alias (string? at most
/// [`crate::remote::MAX_ALIAS`]) and group (string? at most 64).
fn encode_filter_in(f: &Filter, w: &mut Vec<u8>) {
    f.encode(w);
    let hosts: Vec<String> = f.hosts.iter().take(query::MAX_HOSTS).cloned().collect();
    hosts.encode(w);
    f.via.encode(w);
    f.group.encode(w);
}

fn decode_filter_in(r: &mut Reader<'_>) -> Result<Filter, ValueError> {
    let mut f = Filter::decode(r)?;
    let n = list_len(r, query::MAX_HOSTS)?;
    let mut hosts = Vec::with_capacity(n);
    for _ in 0..n {
        hosts.push(s_max(r, query::MAX_HOST_NAME)?);
    }
    f.hosts = hosts;
    f.via = os_max(r, crate::remote::MAX_ALIAS)?;
    f.group = os_max(r, crate::record::body2::MAX_GROUP)?;
    Ok(f)
}

impl Value for At {
    fn encode(&self, w: &mut Vec<u8>) {
        match self {
            Self::Newest => w.uleb(0),
            Self::Row(id) => {
                w.uleb(1);
                w.string(id);
            }
            Self::Time(t) => {
                w.uleb(2);
                t.encode(w);
            }
        }
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(match r.case(3)? {
            0 => Self::Newest,
            1 => {
                let id = s_max(r, query::MAX_ROW_ID)?;
                if !row_id_ok(&id) {
                    return Err(bad("bad row id"));
                }
                Self::Row(id)
            }
            _ => Self::Time(r.u64()?),
        })
    }
}

impl Value for OutSummary {
    fn encode(&self, w: &mut Vec<u8>) {
        w.string(&self.state);
        self.bytes.encode(w);
        self.stored.encode(w);
        self.cut.encode(w);
        self.lost.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            state: s_max(r, 16)?,
            bytes: ou(r)?,
            stored: ou(r)?,
            cut: ou(r)?,
            lost: ou(r)?,
        })
    }
}

impl Value for Row {
    fn encode(&self, w: &mut Vec<u8>) {
        w.string(&self.id);
        w.byte(match self.kind {
            RowKind::Command => 0,
            RowKind::Running => 1,
            RowKind::Session => 2,
            RowKind::Gap => 3,
        });
        self.at.encode(w);
        self.ended.encode(w);
        self.exit.encode(w);
        w.string(&self.run);
        self.pane.encode(w);
        self.cmd.encode(w);
        for s in [
            &self.state,
            &self.command,
            &self.cwd,
            &self.host,
            &self.user,
            &self.session_name,
            &self.window_title,
            &self.tab_title,
            &self.elevated,
            &self.elevated_by,
        ] {
            w_os(w, s);
        }
        self.out.encode(w);
        w_os(w, &self.text);
        w_os(w, &self.excerpt);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        let id = s_max(r, query::MAX_ROW_ID)?;
        if !row_id_ok(&id) {
            return Err(bad("bad row id"));
        }
        let kind = match r.byte()? {
            0 => RowKind::Command,
            1 => RowKind::Running,
            2 => RowKind::Session,
            3 => RowKind::Gap,
            _ => return Err(bad("bad row kind")),
        };
        let at = r.u64()?;
        let ended = ou(r)?;
        let exit = Option::<i32>::decode(r)?;
        let run = s_max(r, 16)?;
        if !run_ok(&run) {
            return Err(bad("bad run"));
        }
        let pane = r.u64()?;
        let cmd = r.u64()?;
        let state = os_max(r, 32)?;
        let command = os_max(r, index::MAX_COMMAND)?;
        let mut f: [Option<String>; 8] = Default::default();
        for x in &mut f {
            *x = os_max(r, index::MAX_FIELD)?;
        }
        let [
            cwd,
            host,
            user,
            session_name,
            window_title,
            tab_title,
            elevated,
            elevated_by,
        ] = f;
        Ok(Self {
            id,
            kind,
            at,
            ended,
            exit,
            run,
            pane,
            cmd,
            state,
            command,
            cwd,
            host,
            user,
            session_name,
            window_title,
            tab_title,
            elevated,
            elevated_by,
            out: Option::<OutSummary>::decode(r)?,
            text: os_max(r, index::MAX_FIELD)?,
            excerpt: os_max(r, MAX_EXCERPT_BYTES)?,
            // Op 2 and 3 rows carry no connection (11 and 13 add it).
            via: None,
            // No row on the wire carries the command it ran under.
            parent: None,
        })
    }
}

/// A row as ops 11 and 13 answer it: the row of 3.2, then its connection
/// (option of alias (string, the alias rule), target and group (string?
/// at most 256 each)).
fn encode_row_via(row: &Row, w: &mut Vec<u8>) {
    row.encode(w);
    match &row.via {
        None => w.bool(false),
        Some(v) => {
            w.bool(true);
            w.string(&v.alias);
            v.target.encode(w);
            v.group.encode(w);
        }
    }
}

/// The parent of [`op::PARENTS`] answers: option of its count (u64, at
/// least 1) and its command line (string?, at most 256 bytes).
fn encode_parent(p: Option<&query::RowParent>, w: &mut Vec<u8>) {
    match p {
        None => w.bool(false),
        Some(p) => {
            w.bool(true);
            p.cmd.encode(w);
            p.command
                .as_deref()
                .map(|c| crate::record::clip(c, index::MAX_FIELD))
                .encode(w);
        }
    }
}

fn decode_parent(r: &mut Reader<'_>) -> Result<Option<query::RowParent>, ValueError> {
    if !r.option_tag()? {
        return Ok(None);
    }
    let cmd = r.u64()?;
    if cmd == 0 {
        return Err(bad("parent count 0"));
    }
    Ok(Some(query::RowParent {
        cmd,
        command: os_max(r, index::MAX_FIELD)?,
    }))
}

fn encode_row_parents(row: &Row, w: &mut Vec<u8>) {
    encode_row_via(row, w);
    encode_parent(row.parent.as_ref(), w);
}

fn decode_row_parents(r: &mut Reader<'_>) -> Result<Row, ValueError> {
    let mut row = decode_row_via(r)?;
    row.parent = decode_parent(r)?;
    Ok(row)
}

fn decode_row_via(r: &mut Reader<'_>) -> Result<Row, ValueError> {
    let mut row = Row::decode(r)?;
    row.via = if r.option_tag()? {
        let alias = s_max(r, crate::remote::MAX_ALIAS)?;
        if !crate::remote::alias_ok(&alias) {
            return Err(bad("bad alias"));
        }
        Some(RowVia {
            alias,
            target: os_max(r, index::MAX_FIELD)?,
            group: os_max(r, index::MAX_FIELD)?,
        })
    } else {
        None
    };
    Ok(row)
}

fn rows_decode_with(
    r: &mut Reader<'_>,
    one: fn(&mut Reader<'_>) -> Result<Row, ValueError>,
) -> Result<Vec<Row>, ValueError> {
    let n = list_len(r, query::MAX_LIMIT)?;
    let mut v = Vec::with_capacity(n.min(64));
    for _ in 0..n {
        v.push(one(r)?);
    }
    Ok(v)
}

fn rows_decode(r: &mut Reader<'_>) -> Result<Vec<Row>, ValueError> {
    rows_decode_with(r, Row::decode)
}

fn rows_encode_via(rows: &[Row], w: &mut Vec<u8>, parents: bool) {
    w.len(rows.len());
    for row in rows {
        if parents {
            encode_row_parents(row, w);
        } else {
            encode_row_via(row, w);
        }
    }
}

fn row_decoder(parents: bool) -> fn(&mut Reader<'_>) -> Result<Row, ValueError> {
    if parents {
        decode_row_parents
    } else {
        decode_row_via
    }
}

fn encode_hits_via(h: &Hits, w: &mut Vec<u8>, parents: bool) {
    rows_encode_via(&h.rows, w, parents);
    h.next.encode(w);
    w.bool(h.done);
    h.note.encode(w);
}

fn decode_hits_via(r: &mut Reader<'_>, parents: bool) -> Result<Hits, ValueError> {
    Ok(Hits {
        rows: rows_decode_with(r, row_decoder(parents))?,
        next: os_max(r, query::MAX_CURSOR)?,
        done: r.bool()?,
        note: os_max(r, MAX_SENTENCE)?,
    })
}

fn encode_timeline_via(t: &Timeline, w: &mut Vec<u8>, parents: bool) {
    rows_encode_via(&t.rows, w, parents);
    t.prev.encode(w);
    t.next.encode(w);
}

fn timeline_ids(r: &mut Reader<'_>, rows: Vec<Row>) -> Result<Timeline, ValueError> {
    if rows.len() > 2 * query::MAX_AROUND + 1 {
        return Err(bad("too many rows"));
    }
    let id = |r: &mut Reader<'_>| -> Result<Option<String>, ValueError> {
        let v = os_max(r, query::MAX_ROW_ID)?;
        if v.as_deref().is_some_and(|i| !row_id_ok(i)) {
            return Err(bad("bad row id"));
        }
        Ok(v)
    };
    Ok(Timeline {
        rows,
        prev: id(r)?,
        next: id(r)?,
    })
}

fn decode_timeline_via(r: &mut Reader<'_>, parents: bool) -> Result<Timeline, ValueError> {
    let rows = rows_decode_with(r, row_decoder(parents))?;
    timeline_ids(r, rows)
}

fn encode_details_via(d: &WireDetails, w: &mut Vec<u8>, parents: bool) {
    d.encode(w);
    d.remote.encode(w);
    if parents {
        encode_parent(d.parent.as_ref(), w);
    }
}

fn decode_details_via(r: &mut Reader<'_>, parents: bool) -> Result<WireDetails, ValueError> {
    let mut d = WireDetails::decode(r)?;
    d.remote = os_max(r, crate::record::MAX_LINE)?;
    if parents {
        d.parent = decode_parent(r)?;
    }
    Ok(d)
}

impl Value for Hits {
    fn encode(&self, w: &mut Vec<u8>) {
        self.rows.encode(w);
        self.next.encode(w);
        w.bool(self.done);
        self.note.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            rows: rows_decode(r)?,
            next: os_max(r, query::MAX_CURSOR)?,
            done: r.bool()?,
            note: os_max(r, MAX_SENTENCE)?,
        })
    }
}

impl Value for Timeline {
    fn encode(&self, w: &mut Vec<u8>) {
        self.rows.encode(w);
        self.prev.encode(w);
        self.next.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        let rows = rows_decode(r)?;
        timeline_ids(r, rows)
    }
}

impl Value for WireDetails {
    fn encode(&self, w: &mut Vec<u8>) {
        w.string(&self.id);
        self.seq.encode(w);
        self.lines.encode(w);
        match &self.state {
            ProofState::Signed(k) => {
                w.uleb(0);
                w.string(k);
            }
            ProofState::NotSignedYet => w.uleb(1),
            ProofState::TooLong => w.uleb(2),
        }
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        let id = s_max(r, query::MAX_ROW_ID)?;
        if !row_id_ok(&id) {
            return Err(bad("bad row id"));
        }
        let seq = r.u64()?;
        let n = list_len(r, query::MAX_PROOF_LINES)?;
        if n == 0 {
            return Err(bad("empty proof"));
        }
        let mut lines = Vec::with_capacity(n.min(64));
        let mut total = 0usize;
        for _ in 0..n {
            let l = s_max(r, crate::record::MAX_LINE)?;
            total += l.len();
            if total > MAX_ANSWER {
                return Err(bad("proof over its bound"));
            }
            lines.push(l);
        }
        let state = match r.case(3)? {
            0 => {
                let k = s_max(r, 64)?;
                if crate::chain::unhex::<32>(&k).is_none() {
                    return Err(bad("bad key"));
                }
                ProofState::Signed(k)
            }
            1 => ProofState::NotSignedYet,
            _ => ProofState::TooLong,
        };
        Ok(Self {
            id,
            seq,
            lines,
            state,
            remote: None,
            parent: None,
        })
    }
}

impl Value for OutEvent {
    fn encode(&self, w: &mut Vec<u8>) {
        match self {
            Self::Data { ms, bytes } => {
                w.uleb(0);
                ms.encode(w);
                w.bytes(bytes);
            }
            Self::Cut { skipped, sgr } => {
                w.uleb(1);
                skipped.encode(w);
                w.bytes(sgr);
            }
            Self::Fullscreen { ms, bytes } => {
                w.uleb(2);
                ms.encode(w);
                bytes.encode(w);
            }
            Self::Resize { cols, rows } => {
                w.uleb(3);
                cols.encode(w);
                rows.encode(w);
            }
            Self::Lost { bytes } => {
                w.uleb(4);
                bytes.encode(w);
            }
            Self::End { exit } => {
                w.uleb(5);
                exit.encode(w);
            }
        }
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(match r.case(6)? {
            0 => Self::Data {
                ms: r.u32()?,
                bytes: r.bytes()?,
            },
            1 => {
                let skipped = r.u64()?;
                let sgr = r.bytes()?;
                if sgr.len() > 256 {
                    return Err(bad("sgr over its bound"));
                }
                Self::Cut { skipped, sgr }
            }
            2 => Self::Fullscreen {
                ms: r.u64()?,
                bytes: r.u64()?,
            },
            3 => Self::Resize {
                cols: r.u16()?,
                rows: r.u16()?,
            },
            4 => Self::Lost { bytes: r.u64()? },
            _ => Self::End {
                exit: Option::<i32>::decode(r)?,
            },
        })
    }
}

impl Value for OutPage {
    fn encode(&self, w: &mut Vec<u8>) {
        self.events.encode(w);
        self.next.encode(w);
        self.total.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        let n = list_len(r, MAX_EVENTS)?;
        let mut events = Vec::with_capacity(n.min(64));
        for _ in 0..n {
            events.push(OutEvent::decode(r)?);
        }
        Ok(Self {
            events,
            next: ou(r)?,
            total: r.u64()?,
        })
    }
}

impl Value for PaneSummary {
    fn encode(&self, w: &mut Vec<u8>) {
        w.string(&self.run);
        self.pane.encode(w);
        for s in [
            &self.session_name,
            &self.window_title,
            &self.tab_title,
            &self.host,
        ] {
            w_os(w, s);
        }
        self.first.encode(w);
        self.last.encode(w);
        self.count.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        let run = s_max(r, 16)?;
        if !run_ok(&run) {
            return Err(bad("bad run"));
        }
        Ok(Self {
            run,
            pane: r.u64()?,
            session_name: os_max(r, index::MAX_FIELD)?,
            window_title: os_max(r, index::MAX_FIELD)?,
            tab_title: os_max(r, index::MAX_FIELD)?,
            host: os_max(r, index::MAX_FIELD)?,
            first: r.u64()?,
            last: r.u64()?,
            count: r.u64()?,
        })
    }
}

impl Value for PanesPage {
    fn encode(&self, w: &mut Vec<u8>) {
        self.panes.encode(w);
        w.bool(self.cut);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        let n = list_len(r, query::MAX_PANES)?;
        let mut panes = Vec::with_capacity(n.min(64));
        for _ in 0..n {
            panes.push(PaneSummary::decode(r)?);
        }
        Ok(Self {
            panes,
            cut: r.bool()?,
        })
    }
}

impl Value for ChainVerify {
    fn encode(&self, w: &mut Vec<u8>) {
        w.string(&self.name);
        w.bool(self.ok);
        self.records.encode(w);
        self.signed.encode(w);
        self.unsigned_tail.encode(w);
        self.broken.encode(w);
        self.forks.encode(w);
        self.key.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        let name = s_max(r, 32)?;
        if !crate::folder::is_chain_name(&name) {
            return Err(bad("bad chain name"));
        }
        Ok(Self {
            name,
            ok: r.bool()?,
            records: r.u64()?,
            signed: r.u64()?,
            unsigned_tail: r.u64()?,
            broken: os_max(r, index::MAX_FIELD)?,
            forks: r.u64()?,
            key: os_max(r, 64)?,
        })
    }
}

impl Value for VerifySummary {
    fn encode(&self, w: &mut Vec<u8>) {
        w.bool(self.ok);
        self.chains.encode(w);
        w.string(&self.text);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        let ok = r.bool()?;
        let n = list_len(r, MAX_HELLO_CHAINS)?;
        let mut chains = Vec::with_capacity(n.min(16));
        for _ in 0..n {
            chains.push(ChainVerify::decode(r)?);
        }
        Ok(Self {
            ok,
            chains,
            text: s_max(r, 4096)?,
        })
    }
}

impl Value for HelloInfo {
    fn encode(&self, w: &mut Vec<u8>) {
        w.byte(self.proto);
        w.string(&self.plugin_version);
        self.machine.encode(w);
        self.user.encode(w);
        self.chains.encode(w);
        self.public_key.encode(w);
        self.anchor.encode(w);
        self.can.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        let proto = r.byte()?;
        let plugin_version = s_max(r, 64)?;
        let machine = os_max(r, 255)?;
        let user = os_max(r, 255)?;
        let n = list_len(r, MAX_HELLO_CHAINS)?;
        let mut chains = Vec::with_capacity(n.min(16));
        for _ in 0..n {
            let c = s_max(r, 32)?;
            if !crate::folder::is_chain_name(&c) {
                return Err(bad("bad chain name"));
            }
            chains.push(c);
        }
        let public_key = os_max(r, 64)?;
        if public_key
            .as_deref()
            .is_some_and(|k| crate::chain::unhex::<32>(k).is_none())
        {
            return Err(bad("bad key"));
        }
        let anchor = if r.option_tag()? {
            let seq = r.u64()?;
            let h = s_max(r, 64)?;
            if crate::chain::unhex::<32>(&h).is_none() {
                return Err(bad("bad anchor"));
            }
            Some((seq, h))
        } else {
            None
        };
        let n = list_len(r, 16)?;
        let mut can = Vec::with_capacity(n);
        for _ in 0..n {
            can.push(s_max(r, 16)?);
        }
        Ok(Self {
            proto,
            plugin_version,
            machine,
            user,
            chains,
            public_key,
            anchor,
            can,
        })
    }
}

fn header(w: &mut Vec<u8>, id: u32, op: u8) {
    w.byte(MAGIC);
    w.byte(PROTO);
    id.encode(w);
    w.byte(op);
}

/// A request message.
pub fn encode_request(id: u32, req: &Request) -> Vec<u8> {
    let mut w = Vec::new();
    header(&mut w, id, req.op());
    // The bit is in the op; the body is the inner request's.
    let req = match req {
        Request::Parents(inner) => inner.as_ref(),
        other => other,
    };
    match req {
        Request::Parents(_) => {}
        Request::Hello(v) => w.bytes(v),
        Request::Search {
            filter,
            cursor,
            limit,
        } => {
            filter.encode(&mut w);
            cursor.encode(&mut w);
            limit.encode(&mut w);
        }
        Request::Timeline {
            run,
            pane,
            at,
            before,
            after,
        } => {
            w.string(run);
            pane.encode(&mut w);
            at.encode(&mut w);
            before.encode(&mut w);
            after.encode(&mut w);
        }
        Request::Details(row) => w.string(row),
        Request::Output { row, from, max } => {
            w.string(row);
            from.encode(&mut w);
            max.encode(&mut w);
        }
        Request::Panes { from, to } => {
            from.encode(&mut w);
            to.encode(&mut w);
        }
        Request::Verify => {}
        Request::Cancel(id) => id.encode(&mut w),
        Request::Records {
            filter,
            cursor,
            limit,
        } => {
            records::encode_filter(filter, &mut w);
            cursor.encode(&mut w);
            limit.encode(&mut w);
        }
        Request::Export { cursor, max } => {
            cursor.encode(&mut w);
            max.encode(&mut w);
        }
        Request::SearchIn {
            filter,
            cursor,
            limit,
        } => {
            encode_filter_in(filter, &mut w);
            cursor.encode(&mut w);
            limit.encode(&mut w);
        }
        Request::DetailsVia(row) => w.string(row),
        Request::TimelineVia {
            run,
            pane,
            at,
            before,
            after,
        } => {
            w.string(run);
            pane.encode(&mut w);
            at.encode(&mut w);
            before.encode(&mut w);
            after.encode(&mut w);
        }
    }
    w
}

/// Why a request could not be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RequestError {
    /// Malformed (the id, when it could be read).
    Malformed(Option<u32>),
    /// An op this version does not know.
    Unsupported(u32),
}

/// Reads a request with every field bounded.
pub fn decode_request(b: &[u8]) -> Result<(u32, Request), RequestError> {
    if b.len() > MAX_REQUEST {
        return Err(RequestError::Malformed(None));
    }
    let mut r = Reader::new(b);
    let head = (|| -> Result<(u32, u8), ValueError> {
        if r.byte()? != MAGIC || r.byte()? != PROTO {
            return Err(bad("not an audit message"));
        }
        Ok((r.u32()?, r.byte()?))
    })();
    let Ok((id, o)) = head else {
        return Err(RequestError::Malformed(None));
    };
    // Ops 11 to 13 may carry the bit that asks for parents; no other op.
    let parents = o & op::PARENTS != 0
        && matches!(
            o & !op::PARENTS,
            op::SEARCH_IN | op::DETAILS_VIA | op::TIMELINE_VIA
        );
    let o = if parents { o & !op::PARENTS } else { o };
    let body = (|| -> Result<Option<Request>, ValueError> {
        Ok(Some(match o {
            op::HELLO => {
                let v = r.bytes()?;
                if v.len() > MAX_VERSIONS {
                    return Err(bad("too many versions"));
                }
                Request::Hello(v)
            }
            op::SEARCH => Request::Search {
                filter: Filter::decode(&mut r)?,
                cursor: os_max(&mut r, query::MAX_CURSOR)?,
                limit: r.u32()?,
            },
            op::TIMELINE | op::TIMELINE_VIA => {
                let run = s_max(&mut r, 16)?;
                if !run_ok(&run) {
                    return Err(bad("bad run"));
                }
                let (pane, at, before, after) = (r.u64()?, At::decode(&mut r)?, r.u32()?, r.u32()?);
                if o == op::TIMELINE {
                    Request::Timeline {
                        run,
                        pane,
                        at,
                        before,
                        after,
                    }
                } else {
                    Request::TimelineVia {
                        run,
                        pane,
                        at,
                        before,
                        after,
                    }
                }
            }
            op::DETAILS | op::DETAILS_VIA => {
                let row = s_max(&mut r, query::MAX_ROW_ID)?;
                if !row_id_ok(&row) {
                    return Err(bad("bad row id"));
                }
                if o == op::DETAILS {
                    Request::Details(row)
                } else {
                    Request::DetailsVia(row)
                }
            }
            op::SEARCH_IN => Request::SearchIn {
                filter: decode_filter_in(&mut r)?,
                cursor: os_max(&mut r, query::MAX_CURSOR)?,
                limit: r.u32()?,
            },
            op::OUTPUT => {
                let row = s_max(&mut r, query::MAX_ROW_ID)?;
                if !row_id_ok(&row) {
                    return Err(bad("bad row id"));
                }
                Request::Output {
                    row,
                    from: r.u64()?,
                    max: r.u32()?,
                }
            }
            op::PANES => Request::Panes {
                from: ou(&mut r)?,
                to: ou(&mut r)?,
            },
            op::VERIFY => Request::Verify,
            op::CANCEL => Request::Cancel(r.u32()?),
            op::RECORDS => Request::Records {
                filter: records::decode_filter(&mut r)?,
                cursor: os_max(&mut r, query::MAX_CURSOR)?,
                limit: r.u32()?,
            },
            op::EXPORT => Request::Export {
                cursor: os_max(&mut r, crate::export::MAX_CURSOR)?,
                max: r.u32()?,
            },
            _ => return Ok(None),
        }))
    })();
    match body {
        Ok(Some(req)) if r.finish().is_ok() => Ok((
            id,
            if parents {
                Request::Parents(Box::new(req))
            } else {
                req
            },
        )),
        Ok(None) => Err(RequestError::Unsupported(id)),
        _ => Err(RequestError::Malformed(Some(id))),
    }
}

/// An answer message.
pub fn encode_reply(id: u32, reply: &Reply) -> Vec<u8> {
    let mut w = Vec::new();
    header(&mut w, id, reply.op());
    let (reply, parents) = match reply {
        Reply::Parents(inner) => (inner.as_ref(), true),
        other => (other, false),
    };
    match reply {
        Reply::Parents(_) => {}
        Reply::Hello(h) => h.encode(&mut w),
        Reply::Hits(h) => h.encode(&mut w),
        Reply::Timeline(t) => t.encode(&mut w),
        Reply::Details(d) => d.encode(&mut w),
        Reply::Output(o) => o.encode(&mut w),
        Reply::Panes(p) => p.encode(&mut w),
        Reply::Verify(v) => v.encode(&mut w),
        Reply::Cancelled => {}
        Reply::Records(p) => p.encode(&mut w),
        Reply::Export(p) => p.encode(&mut w),
        Reply::HitsVia(h) => encode_hits_via(h, &mut w, parents),
        Reply::DetailsVia(d) => encode_details_via(d, &mut w, parents),
        Reply::TimelineVia(t) => encode_timeline_via(t, &mut w, parents),
        Reply::Error(c, s) => {
            w.byte(*c as u8);
            w.string(&crate::record::clip(s, MAX_SENTENCE));
        }
    }
    w
}

/// Reads an answer with every field bounded (the client side: the server
/// is not trusted).
pub fn decode_reply(b: &[u8]) -> Result<(u32, Reply), ValueError> {
    if b.len() > MAX_ANSWER {
        return Err(bad("answer over its bound"));
    }
    let mut r = Reader::new(b);
    if r.byte()? != MAGIC || r.byte()? != PROTO {
        return Err(bad("not an audit message"));
    }
    let id = r.u32()?;
    let o = r.byte()?;
    // The parents bit, on the answers of ops 11 to 13 only.
    let parents = o != op::ERROR
        && o & op::PARENTS != 0
        && matches!(
            o & !(op::PARENTS | op::ANSWER),
            op::SEARCH_IN | op::DETAILS_VIA | op::TIMELINE_VIA
        );
    let o = if parents { o & !op::PARENTS } else { o };
    let reply = match o {
        o if o == op::HELLO | op::ANSWER => Reply::Hello(HelloInfo::decode(&mut r)?),
        o if o == op::SEARCH | op::ANSWER => Reply::Hits(Hits::decode(&mut r)?),
        o if o == op::TIMELINE | op::ANSWER => Reply::Timeline(Timeline::decode(&mut r)?),
        o if o == op::DETAILS | op::ANSWER => {
            Reply::Details(Box::new(WireDetails::decode(&mut r)?))
        }
        o if o == op::OUTPUT | op::ANSWER => Reply::Output(OutPage::decode(&mut r)?),
        o if o == op::PANES | op::ANSWER => Reply::Panes(PanesPage::decode(&mut r)?),
        o if o == op::VERIFY | op::ANSWER => Reply::Verify(VerifySummary::decode(&mut r)?),
        o if o == op::CANCEL | op::ANSWER => Reply::Cancelled,
        o if o == op::RECORDS | op::ANSWER => Reply::Records(RecordsPage::decode(&mut r)?),
        o if o == op::EXPORT | op::ANSWER => {
            Reply::Export(crate::export::ExportPart::decode(&mut r)?)
        }
        o if o == op::SEARCH_IN | op::ANSWER => Reply::HitsVia(decode_hits_via(&mut r, parents)?),
        o if o == op::DETAILS_VIA | op::ANSWER => {
            Reply::DetailsVia(Box::new(decode_details_via(&mut r, parents)?))
        }
        o if o == op::TIMELINE_VIA | op::ANSWER => {
            Reply::TimelineVia(decode_timeline_via(&mut r, parents)?)
        }
        op::ERROR => {
            let c = Code::from_u8(r.byte()?).ok_or(bad("unknown error code"))?;
            Reply::Error(c, s_max(&mut r, MAX_SENTENCE)?)
        }
        _ => return Err(bad("unknown answer")),
    };
    r.finish()?;
    Ok((
        id,
        if parents {
            Reply::Parents(Box::new(reply))
        } else {
            reply
        },
    ))
}

/// `r` as the answer to a request that asked for parents, when it did.
fn with_parents(r: Reply, parents: bool) -> Reply {
    if parents {
        Reply::Parents(Box::new(r))
    } else {
        r
    }
}

/// The encoded size of a row (what a page of rows costs), with its
/// connection and its parent as ops 11 and 13 carry them, so a page fits
/// every answer.
pub fn row_size(r: &Row) -> usize {
    let mut w = Vec::new();
    encode_row_parents(r, &mut w);
    w.len()
}

// ----------------------------------------------------------------- server

/// What the serving instance knows about itself (for `Hello`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ServeInfo {
    /// The plugin's version.
    pub version: String,
    /// The machine's name.
    pub machine: Option<String>,
    /// The account.
    pub user: Option<String>,
    /// The audit public key (hex).
    pub public_key: Option<String>,
    /// The newest signed record.
    pub anchor: Option<(u64, String)>,
    /// The chains of the data folder.
    pub chains: Vec<String>,
    /// The chain it writes and its `session start` sequence number (its
    /// run is the one running).
    pub running: Option<(String, u64)>,
}

/// What the server needs done (the service does it with host calls, the
/// reader and the log).
pub trait ServerIo {
    /// `channels.send`: `Err(true)` when `limited` (try again later),
    /// `Err(false)` when the channel is gone.
    fn send(&mut self, chan: u64, bytes: &[u8]) -> Result<(), bool>;
    /// `channels.close`.
    fn close(&mut self, chan: u64);
    /// Asks the reader thread.
    fn ask(&mut self, t: Ticket, a: Ask);
    /// Drops a waiting ask; whether it waited.
    fn cancel(&mut self, t: Ticket) -> bool;
    /// Writes a record (`access`).
    fn access(&mut self, b: &Body);
    /// Who this instance is.
    fn info(&mut self) -> ServeInfo;
}

#[derive(Debug, Default)]
struct Chan {
    client: u64,
    peer: &'static str,
    admin: bool,
    /// Request ids open (asked, or answered and not sent yet).
    open: BTreeSet<u32>,
    outbox: VecDeque<(Option<u32>, Vec<u8>)>,
    requests: u64,
    bytes: u64,
    bad: u8,
    closing: Option<&'static str>,
}

#[derive(Debug)]
struct Job {
    chan: u64,
    id: u32,
    /// The request's op (its answer's form follows it), without the
    /// parents bit.
    op: u8,
    /// The request asked for parents ([`op::PARENTS`]).
    parents: bool,
    cancelled: bool,
}

/// The serving side of every `audit` channel of this instance.
#[derive(Debug, Default)]
pub struct Server {
    chans: BTreeMap<u64, Chan>,
    peers: VecDeque<(u64, bool)>,
    jobs: HashMap<Ticket, Job>,
    next: u64,
}

fn reason_word(r: CloseReason) -> &'static str {
    match r {
        CloseReason::Normal => "normal",
        CloseReason::Refused => "refused",
        CloseReason::PluginGone => "plugin-gone",
        CloseReason::Limit => "limit",
        CloseReason::Detached => "detached",
    }
}

/// The sentence a connection that may not read gets.
pub fn not_admin_sentence(machine: &str) -> String {
    format!("Only an administrator connection can read the audit log of {machine}.")
}

impl Server {
    /// A new server.
    pub fn new() -> Self {
        Self::default()
    }

    /// Requests asked and not answered, or answers not sent.
    pub fn busy(&self) -> bool {
        !self.jobs.is_empty() || self.chans.values().any(|c| !c.outbox.is_empty())
    }

    /// Channels open.
    pub fn channels(&self) -> usize {
        self.chans.len()
    }

    /// `channels2-guest.on-channel-peer`: before the channel's `opened`.
    pub fn on_peer(&mut self, p: ChannelPeer) {
        self.peers.retain(|(c, _)| *c != p.chan);
        self.peers.push_back((p.chan, p.admin));
        while self.peers.len() > MAX_PEERS {
            self.peers.pop_front();
        }
    }

    /// `channels-guest.on-channel`.
    pub fn on_event(&mut self, io: &mut dyn ServerIo, e: ChannelEvent) {
        match e {
            ChannelEvent::Opened(o) => {
                if o.name != CHANNEL {
                    return;
                }
                let admin = self
                    .peers
                    .iter()
                    .position(|(c, _)| *c == o.chan)
                    .and_then(|i| self.peers.remove(i))
                    .map(|(_, a)| a);
                let peer = match admin {
                    Some(true) => "admin",
                    Some(false) => "not-admin",
                    None => "unknown",
                };
                let ok = admin == Some(true)
                    && o.role == ClientRole::ReadWrite
                    && self.chans.len() < MAX_CHANNELS;
                io.access(&body2::access(
                    "opened",
                    o.client,
                    peer,
                    admin == Some(true),
                    0,
                    0,
                    None,
                ));
                if !ok {
                    let machine = io.info().machine.unwrap_or_else(|| "this machine".into());
                    let m = encode_reply(
                        0,
                        &Reply::Error(Code::Refused, not_admin_sentence(&machine)),
                    );
                    let sent = io.send(o.chan, &m).is_ok();
                    io.close(o.chan);
                    io.access(&body2::access(
                        "closed",
                        o.client,
                        peer,
                        admin == Some(true),
                        0,
                        if sent { m.len() as u64 } else { 0 },
                        Some("refused"),
                    ));
                    return;
                }
                self.chans.insert(
                    o.chan,
                    Chan {
                        client: o.client,
                        peer,
                        admin: true,
                        ..Chan::default()
                    },
                );
            }
            ChannelEvent::Data(chan, bytes) => self.on_data(io, chan, &bytes),
            ChannelEvent::Closed(chan, why) => self.end(io, chan, reason_word(why), false),
        }
    }

    fn end(&mut self, io: &mut dyn ServerIo, chan: u64, why: &str, close: bool) {
        let Some(c) = self.chans.remove(&chan) else {
            return;
        };
        let mine: Vec<Ticket> = self
            .jobs
            .iter()
            .filter(|(_, j)| j.chan == chan)
            .map(|(t, _)| *t)
            .collect();
        for t in mine {
            io.cancel(t);
            self.jobs.remove(&t);
        }
        if close {
            io.close(chan);
        }
        io.access(&body2::access(
            "closed",
            c.client,
            c.peer,
            c.admin,
            c.requests,
            c.bytes,
            Some(why),
        ));
    }

    fn reply(&mut self, chan: u64, id: Option<u32>, r: &Reply) {
        let m = encode_reply(id.unwrap_or(0), r);
        let m = if m.len() > MAX_ANSWER {
            encode_reply(
                id.unwrap_or(0),
                &Reply::Error(Code::Failed, "The answer was too large.".into()),
            )
        } else {
            m
        };
        if let Some(c) = self.chans.get_mut(&chan) {
            c.outbox.push_back((id, m));
        }
    }

    fn on_data(&mut self, io: &mut dyn ServerIo, chan: u64, bytes: &[u8]) {
        let Some(c) = self.chans.get_mut(&chan) else {
            return;
        };
        if c.closing.is_some() {
            return;
        }
        match decode_request(bytes) {
            Err(RequestError::Malformed(id)) => {
                c.bad += 1;
                let close = c.bad >= MAX_BAD;
                self.reply(
                    chan,
                    id,
                    &Reply::Error(Code::Malformed, "The request could not be read.".into()),
                );
                if close && let Some(c) = self.chans.get_mut(&chan) {
                    c.closing = Some("malformed");
                }
            }
            Err(RequestError::Unsupported(id)) => {
                c.requests += 1;
                self.reply(
                    chan,
                    Some(id),
                    &Reply::Error(Code::Unsupported, "This request is not known here.".into()),
                );
            }
            Ok((id, Request::Cancel(target))) => {
                c.bad = 0;
                c.requests += 1;
                let t = self
                    .jobs
                    .iter_mut()
                    .find(|(_, j)| j.chan == chan && j.id == target);
                if let Some((t, j)) = t {
                    j.cancelled = true;
                    let t = *t;
                    if io.cancel(t) {
                        self.jobs.remove(&t);
                        if let Some(c) = self.chans.get_mut(&chan) {
                            c.open.remove(&target);
                        }
                        self.reply(
                            chan,
                            Some(target),
                            &Reply::Error(Code::Cancelled, "Cancelled.".into()),
                        );
                    }
                }
                self.reply(chan, Some(id), &Reply::Cancelled);
            }
            Ok((id, req)) => {
                c.bad = 0;
                c.requests += 1;
                if c.open.contains(&id) {
                    self.reply(
                        chan,
                        Some(id),
                        &Reply::Error(Code::Malformed, "That request is open already.".into()),
                    );
                    return;
                }
                if c.open.len() >= MAX_OPEN {
                    self.reply(
                        chan,
                        Some(id),
                        &Reply::Error(
                            Code::Busy,
                            "Four requests are open; wait for an answer.".into(),
                        ),
                    );
                    return;
                }
                c.open.insert(id);
                let (req, parents) = match req {
                    Request::Parents(inner) => (*inner, true),
                    other => (other, false),
                };
                let req_op = req.op();
                let ask = match req {
                    // Never decoded inside another (`decode_request`).
                    Request::Parents(_) => {
                        self.reply(
                            chan,
                            Some(id),
                            &Reply::Error(Code::Unsupported, "Not an answerable request.".into()),
                        );
                        return;
                    }
                    Request::Hello(_) => {
                        let i = io.info();
                        let h = HelloInfo {
                            proto: PROTO,
                            plugin_version: crate::record::clip(&i.version, 64),
                            machine: i.machine.map(|m| crate::record::clip(&m, 255)),
                            user: i.user.map(|m| crate::record::clip(&m, 255)),
                            chains: i.chains.into_iter().take(MAX_HELLO_CHAINS).collect(),
                            public_key: i.public_key,
                            anchor: i.anchor,
                            can: [
                                "search",
                                "timeline",
                                "details",
                                "output",
                                "panes",
                                "verify",
                                "records",
                                "export",
                                can::SEARCH_IN,
                                can::DETAILS_VIA,
                                can::TIMELINE_VIA,
                                can::PARENTS,
                            ]
                            .iter()
                            .map(|s| (*s).to_owned())
                            .collect(),
                        };
                        self.reply(chan, Some(id), &Reply::Hello(h));
                        return;
                    }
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
                        filter: filter.bounded(),
                        cursor,
                        limit: (limit as usize).clamp(1, query::MAX_LIMIT),
                        bytes: ROWS_BUDGET,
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
                        before: (before as usize).min(query::MAX_AROUND),
                        after: (after as usize).min(query::MAX_AROUND),
                    },
                    Request::Details(row) | Request::DetailsVia(row) => Ask::Details { row },
                    Request::Output { row, from, max } => Ask::Output {
                        row,
                        from,
                        max: (max as usize).clamp(1, MAX_OUTPUT).min(OUTPUT_BUDGET),
                    },
                    Request::Panes { from, to } => Ask::Panes { from, to },
                    Request::Verify => Ask::Verify,
                    Request::Records {
                        filter,
                        cursor,
                        limit,
                    } => Ask::Records {
                        filter,
                        cursor,
                        limit: (limit as usize).clamp(1, records::MAX_ROWS),
                        bytes: ROWS_BUDGET,
                        ctx: records::ListCtx {
                            running: io.info().running,
                            now: crate::clock::Clock::now_ms(&crate::clock::SystemClock::default()),
                        },
                    },
                    // No chain of its own (the log is not running): an
                    // empty part, which the window says it could not read.
                    Request::Export { cursor, max } => Ask::Export {
                        chain: io.info().running.map(|(c, _)| c).unwrap_or_default(),
                        cursor,
                        max: (max as usize).clamp(1, crate::export::MAX_PART_BYTES),
                    },
                    Request::Cancel(_) => return,
                };
                self.next += 1;
                let t = SERVER_TICKET | self.next;
                self.jobs.insert(
                    t,
                    Job {
                        chan,
                        id,
                        op: req_op,
                        parents,
                        cancelled: false,
                    },
                );
                io.ask(t, ask);
            }
        }
    }

    /// An answer of the reader thread to one of this server's tickets.
    pub fn on_answer(&mut self, t: Ticket, a: Answer) {
        let Some(j) = self.jobs.remove(&t) else {
            return;
        };
        if j.cancelled {
            self.reply(
                j.chan,
                Some(j.id),
                &Reply::Error(Code::Cancelled, "Cancelled.".into()),
            );
            return;
        }
        let r = match a {
            // The engine stopped the page at [`ROWS_BUDGET`]; an answer
            // still too large is refused whole by `reply` (never cut: its
            // cursor would skip what was cut).
            Answer::Hits(h) if j.op == op::SEARCH_IN => with_parents(Reply::HitsVia(h), j.parents),
            Answer::Hits(h) => Reply::Hits(h),
            Answer::Timeline(mut tl) => {
                let via = j.op == op::TIMELINE_VIA;
                let parents = j.parents;
                let wrap = |t: Timeline| {
                    if via {
                        with_parents(Reply::TimelineVia(t), parents)
                    } else {
                        Reply::Timeline(t)
                    }
                };
                // Too large: drop rows from the older end; the page then
                // starts after the newest dropped one.
                while tl.rows.len() > 1 && encode_reply(j.id, &wrap(tl.clone())).len() > MAX_ANSWER
                {
                    let d = tl.rows.remove(0);
                    tl.prev = Some(d.id);
                }
                wrap(tl)
            }
            Answer::Details(d) => {
                let w = WireDetails {
                    id: d.row.id.clone(),
                    seq: d.seq,
                    lines: d.proof.lines,
                    state: d.proof.state,
                    remote: None,
                    parent: None,
                };
                if j.op == op::DETAILS_VIA {
                    let w = WireDetails {
                        parent: d.row.parent.clone().filter(|_| j.parents),
                        ..w
                    };
                    let with = WireDetails {
                        remote: d.remote.map(|f| f.line),
                        ..w.clone()
                    };
                    let r = with_parents(Reply::DetailsVia(Box::new(with)), j.parents);
                    // The proof first: without the connection's line when
                    // both do not fit one answer.
                    if encode_reply(j.id, &r).len() <= MAX_ANSWER {
                        r
                    } else {
                        with_parents(Reply::DetailsVia(Box::new(w)), j.parents)
                    }
                } else {
                    Reply::Details(Box::new(w))
                }
            }
            Answer::Output(o) => Reply::Output(o),
            Answer::Panes(mut p) => {
                let mut cut = false;
                while !p.is_empty()
                    && encode_reply(
                        j.id,
                        &Reply::Panes(PanesPage {
                            panes: p.clone(),
                            cut: true,
                        }),
                    )
                    .len()
                        > MAX_ANSWER
                {
                    p.truncate(p.len() * 3 / 4);
                    cut = true;
                }
                Reply::Panes(PanesPage { panes: p, cut })
            }
            Answer::Verify(v) => Reply::Verify(v),
            Answer::Records(p) => Reply::Records(p),
            Answer::Export(p) => Reply::Export(p),
            Answer::Failed(e) => error_of(&e),
        };
        self.reply(j.chan, Some(j.id), &r);
    }

    /// Sends what waits, as far as the channels take it; closes channels
    /// that asked to be closed once their last message is out.
    pub fn flush(&mut self, io: &mut dyn ServerIo) {
        let chans: Vec<u64> = self.chans.keys().copied().collect();
        for chan in chans {
            while let Some(c) = self.chans.get_mut(&chan) {
                let Some((id, m)) = c.outbox.front().cloned() else {
                    break;
                };
                match io.send(chan, &m) {
                    Ok(()) => {
                        c.outbox.pop_front();
                        c.bytes += m.len() as u64;
                        if let Some(id) = id
                            && !self.jobs.values().any(|j| j.chan == chan && j.id == id)
                        {
                            c.open.remove(&id);
                        }
                    }
                    // `limited`: on the next tick.
                    Err(true) => break,
                    Err(false) => {
                        self.end(io, chan, "detached", false);
                        break;
                    }
                }
            }
            if let Some(c) = self.chans.get(&chan)
                && c.outbox.is_empty()
                && let Some(why) = c.closing
            {
                self.end(io, chan, why, true);
            }
        }
    }
}

/// The error answer of a failed question.
pub fn error_of(e: &QueryError) -> Reply {
    let code = match e {
        QueryError::NoSuchRow | QueryError::Removed | QueryError::PageGone => Code::Gone,
        QueryError::Cancelled => Code::Cancelled,
        QueryError::Busy => Code::Busy,
        QueryError::Invalid(_) => Code::Malformed,
        _ => Code::Failed,
    };
    Reply::Error(code, e.sentence())
}
