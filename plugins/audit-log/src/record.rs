//! Records as lines (FORMAT.md sections 2 and 3): a table of kinds and
//! their fields drives both the writer and the strict parser, and a parsed
//! record of a known kind must re-encode to exactly its line (canonical
//! form), so two verifiers cannot read one line two ways.

use serde_json::Value as Json;

use crate::chain::{self, Hash};

/// Format version 1 (`log/`; sealed, read and verified only).
pub const V1: u64 = 1;
/// Format version 2 (`log2/`, `log2@<run>/`).
pub const V2: u64 = 2;
/// The version new chains are written in.
pub const VERSION: u64 = V2;
/// Longest line, without its line feed.
pub const MAX_LINE: usize = 64 * 1024;

/// A field's type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ty {
    /// u64.
    U,
    /// u64 or null.
    OptU,
    /// i64 or null.
    OptI,
    /// string.
    S,
    /// string or null.
    OptS,
    /// bool.
    B,
    /// list of strings.
    L,
    /// 64 hex digits.
    Hash,
    /// 64 hex digits or null (a hash).
    OptHash,
    /// 64 hex digits or null (a public key).
    Key,
    /// 128 hex digits or null (a signature); always the last field.
    Sig,
}

/// A field's value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Val {
    /// A number.
    U(u64),
    /// A signed number.
    I(i64),
    /// A string.
    S(String),
    /// A boolean.
    B(bool),
    /// A list of strings.
    L(Vec<String>),
    /// `null`.
    Null,
}

/// A kind's fields in order.
pub type Fields = &'static [(&'static str, Ty)];

const SEGMENT: Fields = &[
    ("index", Ty::U),
    ("reason", Ty::S),
    ("key", Ty::Key),
    ("sig", Ty::Sig),
];
const CHECKPOINT: Fields = &[
    ("reason", Ty::S),
    ("records", Ty::U),
    ("key", Ty::Key),
    ("sig", Ty::Sig),
];
const SETTINGS: Fields = &[
    ("command_text", Ty::B),
    ("retention_days", Ty::U),
    ("redact_patterns", Ty::U),
    ("recording_profiles", Ty::U),
    ("recording_max_mb", Ty::U),
    ("rejected_patterns", Ty::U),
];
const GAP: Fields = &[
    ("reason", Ty::S),
    ("count", Ty::OptU),
    ("kinds", Ty::L),
    ("detail", Ty::S),
];
const KEY: Fields = &[("previous", Ty::Key), ("current", Ty::Key)];
const RETENTION: Fields = &[
    ("removed_through_seq", Ty::U),
    ("removed_through_hash", Ty::Hash),
    ("segments", Ty::U),
    ("days", Ty::U),
];
/// Version 2 `retention`: `log` names the previous log when that log was
/// removed whole (null: the chain's own segments).
const RETENTION_V2: [(&str, Ty); 5] = concat(&[RETENTION, &[("log", Ty::OptS)]]);
/// Version 2 `settings`: the output settings in force follow.
const SETTINGS_V2: [(&str, Ty); 13] = concat(&[
    SETTINGS,
    &[
        ("output_capture", Ty::B),
        ("output_command_kb", Ty::U),
        ("output_budget_mb", Ty::U),
        ("output_days", Ty::U),
        ("output_fullscreen", Ty::S),
        ("output_unmarked", Ty::B),
        ("output_encrypt", Ty::B),
    ],
]);
const RECORDING: Fields = &[
    ("event", Ty::S),
    ("pane", Ty::U),
    ("file", Ty::S),
    ("bytes", Ty::U),
];

/// Every kind of version 1 (FORMAT.md section 3) with its fields in order.
pub const KINDS: &[(&str, Fields)] = &[
    ("segment", SEGMENT),
    ("checkpoint", CHECKPOINT),
    (
        "session",
        &[
            ("event", Ty::S),
            ("api", Ty::S),
            ("version", Ty::S),
            ("command_text", Ty::B),
        ],
    ),
    ("settings", SETTINGS),
    (
        "command",
        &[
            ("pane", Ty::U),
            ("tab", Ty::U),
            ("window", Ty::U),
            ("command", Ty::OptS),
            ("redacted", Ty::L),
            ("cwd", Ty::OptS),
            ("host", Ty::OptS),
            ("profile", Ty::OptS),
            ("exit", Ty::OptI),
            ("started", Ty::OptU),
            ("finished", Ty::U),
            ("duration_ms", Ty::OptU),
        ],
    ),
    (
        "pane",
        &[
            ("event", Ty::S),
            ("pane", Ty::U),
            ("tab", Ty::OptU),
            ("window", Ty::OptU),
            ("profile", Ty::OptS),
        ],
    ),
    ("gap", GAP),
    ("key", KEY),
    ("retention", RETENTION),
    ("recording", RECORDING),
    (
        "capability",
        &[
            ("plugin", Ty::S),
            ("capability", Ty::S),
            ("count", Ty::U),
            ("first", Ty::U),
            ("last", Ty::U),
        ],
    ),
];

/// The fields a command shares with its `begin` record (version 2).
const BEGIN: Fields = &[
    ("run", Ty::S),
    ("pane", Ty::U),
    ("tab", Ty::U),
    ("window", Ty::U),
    ("cmd", Ty::U),
    ("session", Ty::OptU),
    ("session_name", Ty::OptS),
    ("window_title", Ty::OptS),
    ("tab_title", Ty::OptS),
    ("command", Ty::OptS),
    ("redacted", Ty::L),
    ("cwd", Ty::OptS),
    ("host", Ty::OptS),
    ("profile", Ty::OptS),
    ("user", Ty::OptS),
    ("started", Ty::U),
];

/// The end of a command (version 2), between the `begin` fields and the
/// output reference.
const END: Fields = &[
    ("state", Ty::S),
    ("exit", Ty::OptI),
    ("finished", Ty::U),
    ("duration_ms", Ty::OptU),
    ("elevated", Ty::OptS),
    ("elevated_by", Ty::OptS),
    ("typed_by", Ty::L),
];

/// Where a command's or a slice's output is (version 2).
const OUT: Fields = &[
    ("out_state", Ty::S),
    ("out_frame", Ty::OptS),
    ("out_hash", Ty::OptHash),
    ("out_file", Ty::OptS),
    ("out_offset", Ty::OptU),
    ("out_stored", Ty::OptU),
    ("out_bytes", Ty::OptU),
    ("out_cut", Ty::OptU),
    ("out_lost", Ty::OptU),
    ("out_fullscreen_ms", Ty::OptU),
    ("out_redacted", Ty::L),
];

const fn concat<const N: usize>(parts: &[Fields]) -> [(&'static str, Ty); N] {
    let mut out = [("", Ty::U); N];
    let mut n = 0;
    let mut p = 0;
    while p < parts.len() {
        let mut i = 0;
        while i < parts[p].len() {
            out[n] = parts[p][i];
            n += 1;
            i += 1;
        }
        p += 1;
    }
    assert!(n == N, "field count");
    out
}

const COMMAND_V2: [(&str, Ty); 34] = concat(&[BEGIN, END, OUT]);
const OUTPUT_V2: [(&str, Ty); 15] = concat(&[
    &[
        ("run", Ty::S),
        ("pane", Ty::U),
        ("from", Ty::U),
        ("to", Ty::U),
    ],
    OUT,
]);

/// `remote` (version 2, revision 2): what this terminal knows about the
/// ssh connection a command or a slice ran in.
const REMOTE: Fields = &[
    ("run", Ty::S),
    ("pane", Ty::U),
    ("cmd", Ty::U),
    ("from", Ty::OptU),
    ("via", Ty::S),
    ("alias", Ty::S),
    ("env", Ty::OptS),
    ("target", Ty::OptS),
    ("jump", Ty::OptS),
    ("group", Ty::OptS),
    ("marks", Ty::S),
    ("parent_cmd", Ty::OptU),
    ("source", Ty::S),
];

/// `nested` (version 2, revision 3): the command `cmd` of a pane ran under
/// its command `parent_cmd` (an entry the terminal told apart from the
/// command it ran in: the marks of a program that command ran, such as the
/// shell of a host reached with a typed `ssh`).
const NESTED: Fields = &[
    ("run", Ty::S),
    ("pane", Ty::U),
    ("cmd", Ty::U),
    ("parent_cmd", Ty::U),
];

/// The revision of version 2 this code writes and reads (FORMAT.md): a
/// revision adds kinds and never changes one, so a verifier of an earlier
/// revision reads a later chain with the new kinds as unknown ones.
pub const REVISION: u32 = 3;

/// Kinds a revision of version 2 added, with the revision.
const ADDED_IN: &[(&str, u32)] = &[("remote", 2), ("nested", 3)];

/// Every kind of version 2 with its fields in order.
pub const KINDS_V2: &[(&str, Fields)] = &[
    ("segment", SEGMENT),
    ("checkpoint", CHECKPOINT),
    (
        "session",
        &[
            ("event", Ty::S),
            ("api", Ty::S),
            ("version", Ty::S),
            ("command_text", Ty::B),
            ("run", Ty::S),
            ("host_kind", Ty::S),
            ("machine", Ty::OptS),
            ("user", Ty::OptS),
            ("uid", Ty::OptU),
            ("pid", Ty::OptU),
            ("exe", Ty::OptS),
            ("dev_build", Ty::B),
            ("instance", Ty::S),
            ("holder", Ty::OptS),
        ],
    ),
    (
        "chain",
        &[
            ("id", Ty::S),
            ("previous", Ty::OptS),
            ("previous_seq", Ty::OptU),
            ("previous_hash", Ty::OptHash),
            ("previous_state", Ty::S),
        ],
    ),
    ("settings", &SETTINGS_V2),
    ("begin", BEGIN),
    ("command", &COMMAND_V2),
    ("output", &OUTPUT_V2),
    (
        "output-retention",
        &[
            ("files", Ty::U),
            ("through_file", Ty::S),
            ("bytes", Ty::U),
            ("reason", Ty::S),
            ("folder", Ty::OptS),
        ],
    ),
    (
        "access",
        &[
            ("event", Ty::S),
            ("client", Ty::U),
            ("peer", Ty::S),
            ("admin", Ty::B),
            ("requests", Ty::U),
            ("bytes", Ty::U),
            ("ended", Ty::OptS),
        ],
    ),
    (
        "pane",
        &[
            ("event", Ty::S),
            ("run", Ty::S),
            ("pane", Ty::U),
            ("tab", Ty::OptU),
            ("window", Ty::OptU),
            ("profile", Ty::OptS),
        ],
    ),
    ("gap", GAP),
    ("key", KEY),
    ("retention", &RETENTION_V2),
    ("recording", RECORDING),
    ("remote", REMOTE),
    ("nested", NESTED),
];

/// The kinds table of a version.
pub fn kinds(v: u64) -> Option<&'static [(&'static str, Fields)]> {
    match v {
        V1 => Some(KINDS),
        V2 => Some(KINDS_V2),
        _ => None,
    }
}

/// The fields of a known kind of version 1.
pub fn schema(kind: &str) -> Option<Fields> {
    schema_v(V1, kind)
}

/// The fields of a known kind of version `v`.
pub fn schema_v(v: u64, kind: &str) -> Option<Fields> {
    kinds(v)?.iter().find(|(k, _)| *k == kind).map(|(_, f)| *f)
}

/// The fields of a known kind of version `v` as revision `rev` of the
/// format knew them (a kind added later is unknown there).
pub fn schema_rev(v: u64, kind: &str, rev: u32) -> Option<Fields> {
    if v == V2 && ADDED_IN.iter().any(|(k, r)| *k == kind && *r > rev) {
        return None;
    }
    schema_v(v, kind)
}

/// Whether records of `kind` are signed.
pub fn is_signed(kind: &str) -> bool {
    matches!(kind, "segment" | "checkpoint")
}

/// One record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    /// Format version.
    pub v: u64,
    /// Sequence number.
    pub seq: u64,
    /// Wall clock, ms.
    pub t: u64,
    /// Hash of the previous record.
    pub prev: Hash,
    /// Kind.
    pub kind: String,
    /// Fields after `kind`, in schema order (empty for unknown kinds).
    pub fields: Vec<(String, Val)>,
}

/// A record's content before the chain fields are known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Body {
    /// Format version.
    pub v: u64,
    /// Kind (one of [`KINDS`] or [`KINDS_V2`], by `v`).
    pub kind: &'static str,
    /// Values in schema order.
    pub values: Vec<Val>,
}

impl Body {
    /// A version 1 body of `kind` from values in schema order.
    ///
    /// # Panics
    /// When `kind` is unknown or the values do not fit its schema: a bug
    /// in this crate, never input.
    pub fn new(kind: &'static str, values: Vec<Val>) -> Self {
        Self::new_v(V1, kind, values)
    }

    /// A body of `kind` in version `v` from values in schema order.
    ///
    /// # Panics
    /// As [`Body::new`].
    pub fn new_v(v: u64, kind: &'static str, values: Vec<Val>) -> Self {
        let s = schema_v(v, kind).expect("known kind");
        assert_eq!(s.len(), values.len(), "{kind}: field count");
        for ((name, ty), x) in s.iter().zip(&values) {
            assert!(fits(*ty, x), "{kind}.{name}: {x:?} is not {ty:?}");
        }
        Self { v, kind, values }
    }

    /// The same body in version `v`, when its kind has the same fields
    /// there (the kinds both versions share).
    pub fn at(&self, v: u64) -> Option<Self> {
        if v == self.v {
            return Some(self.clone());
        }
        (schema_v(v, self.kind)? == schema_v(self.v, self.kind)?)
            .then(|| Self { v, ..self.clone() })
    }

    /// The value of a field.
    pub fn get(&self, name: &str) -> Option<&Val> {
        let s = schema_v(self.v, self.kind)?;
        s.iter()
            .position(|(n, _)| *n == name)
            .and_then(|i| self.values.get(i))
    }
}

fn fits(ty: Ty, v: &Val) -> bool {
    match (ty, v) {
        (Ty::U, Val::U(_)) | (Ty::S, Val::S(_)) | (Ty::B, Val::B(_)) | (Ty::L, Val::L(_)) => true,
        (Ty::OptU, Val::U(_) | Val::Null)
        | (Ty::OptI, Val::I(_) | Val::Null)
        | (Ty::OptS, Val::S(_) | Val::Null) => true,
        (Ty::Hash | Ty::OptHash | Ty::Key, Val::S(s)) => chain::unhex::<32>(s).is_some(),
        (Ty::OptHash | Ty::Key | Ty::Sig, Val::Null) => true,
        (Ty::Sig, Val::S(s)) => chain::unhex::<64>(s).is_some(),
        _ => false,
    }
}

fn push_json_str(out: &mut String, s: &str) {
    // serde_json's escaping: `"`, `\`, control characters; everything else
    // as UTF-8. Serialising a `str` cannot fail.
    out.push_str(&serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into()));
}

fn push_val(out: &mut String, v: &Val) {
    match v {
        Val::U(n) => out.push_str(&n.to_string()),
        Val::I(n) => out.push_str(&n.to_string()),
        Val::S(s) => push_json_str(out, s),
        Val::B(b) => out.push_str(if *b { "true" } else { "false" }),
        Val::Null => out.push_str("null"),
        Val::L(l) => {
            out.push('[');
            for (i, s) in l.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                push_json_str(out, s);
            }
            out.push(']');
        }
    }
}

fn header(v: u64, seq: u64, t: u64, prev: &Hash, kind: &str) -> String {
    let mut out = String::with_capacity(160);
    out.push_str("{\"v\":");
    out.push_str(&v.to_string());
    out.push_str(",\"seq\":");
    out.push_str(&seq.to_string());
    out.push_str(",\"t\":");
    out.push_str(&t.to_string());
    out.push_str(",\"prev\":\"");
    out.push_str(&chain::hex(prev));
    out.push_str("\",\"kind\":");
    push_json_str(&mut out, kind);
    out
}

impl Record {
    /// A record of `body` at `seq`, `t`, chained to `prev`.
    pub fn new(seq: u64, t: u64, prev: Hash, body: &Body) -> Self {
        let s = schema_v(body.v, body.kind).unwrap_or(&[]);
        Self {
            v: body.v,
            seq,
            t,
            prev,
            kind: body.kind.to_owned(),
            fields: s
                .iter()
                .zip(&body.values)
                .map(|((n, _), v)| ((*n).to_owned(), v.clone()))
                .collect(),
        }
    }

    /// The line, without its line feed.
    pub fn to_line(&self) -> String {
        let mut out = header(self.v, self.seq, self.t, &self.prev, &self.kind);
        for (n, v) in &self.fields {
            out.push_str(",\"");
            out.push_str(n);
            out.push_str("\":");
            push_val(&mut out, v);
        }
        out.push('}');
        out
    }

    /// The value of a field.
    pub fn get(&self, name: &str) -> Option<&Val> {
        self.fields.iter().find(|(n, _)| n == name).map(|(_, v)| v)
    }

    /// A string field.
    pub fn str(&self, name: &str) -> Option<&str> {
        match self.get(name)? {
            Val::S(s) => Some(s),
            _ => None,
        }
    }

    /// A number field.
    pub fn u64(&self, name: &str) -> Option<u64> {
        match self.get(name)? {
            Val::U(n) => Some(*n),
            _ => None,
        }
    }

    /// A signed number field.
    pub fn i64(&self, name: &str) -> Option<i64> {
        match self.get(name)? {
            Val::I(n) => Some(*n),
            Val::U(n) => i64::try_from(*n).ok(),
            _ => None,
        }
    }

    /// A list field.
    pub fn list(&self, name: &str) -> &[String] {
        match self.get(name) {
            Some(Val::L(l)) => l,
            _ => &[],
        }
    }

    /// Whether the kind is one of its version's kinds.
    pub fn known(&self) -> bool {
        schema_v(self.v, &self.kind).is_some()
    }
}

/// Why a line is not a valid record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParseError {
    /// Over [`MAX_LINE`].
    TooLong(usize),
    /// Not a JSON object, a field missing, extra or of the wrong type, or
    /// not in canonical form.
    Malformed(String),
    /// `v` is neither [`V1`] nor [`V2`].
    Version(Json),
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLong(n) => write!(f, "line of {n} bytes is over the limit"),
            Self::Malformed(m) => write!(f, "malformed record: {m}"),
            Self::Version(v) => write!(f, "unsupported format version {v}"),
        }
    }
}

impl std::error::Error for ParseError {}

fn bad(m: impl Into<String>) -> ParseError {
    ParseError::Malformed(m.into())
}

fn to_val(ty: Ty, name: &str, j: &Json) -> Result<Val, ParseError> {
    let wrong = || bad(format!("{name} has the wrong type"));
    let v = match (ty, j) {
        (Ty::OptU | Ty::OptI | Ty::OptS | Ty::OptHash | Ty::Key | Ty::Sig, Json::Null) => Val::Null,
        (Ty::U | Ty::OptU, Json::Number(n)) => Val::U(n.as_u64().ok_or_else(wrong)?),
        (Ty::OptI, Json::Number(n)) => Val::I(n.as_i64().ok_or_else(wrong)?),
        (Ty::S | Ty::OptS | Ty::Hash | Ty::OptHash | Ty::Key | Ty::Sig, Json::String(s)) => {
            Val::S(s.clone())
        }
        (Ty::B, Json::Bool(b)) => Val::B(*b),
        (Ty::L, Json::Array(a)) => Val::L(
            a.iter()
                .map(|e| e.as_str().map(str::to_owned).ok_or_else(wrong))
                .collect::<Result<_, _>>()?,
        ),
        _ => return Err(wrong()),
    };
    if !fits(ty, &v) {
        return Err(wrong());
    }
    Ok(v)
}

/// Parses one line (without its line feed) strictly.
pub fn parse_line(line: &[u8]) -> Result<Record, ParseError> {
    parse_line_rev(line, REVISION)
}

/// [`parse_line`] as revision `rev` of the format reads a line: a kind a
/// later revision added is an unknown kind (only its header is checked).
/// What a verifier of that revision does with a newer chain.
pub fn parse_line_rev(line: &[u8], rev: u32) -> Result<Record, ParseError> {
    if line.len() > MAX_LINE {
        return Err(ParseError::TooLong(line.len()));
    }
    let j: Json = serde_json::from_slice(line).map_err(|e| bad(e.to_string()))?;
    let Json::Object(map) = j else {
        return Err(bad("not an object"));
    };
    let vj = map.get("v").ok_or_else(|| bad("no v"))?;
    let v = match vj.as_u64() {
        Some(v @ (V1 | V2)) => v,
        _ => return Err(ParseError::Version(vj.clone())),
    };
    let num = |k: &str| {
        map.get(k)
            .and_then(Json::as_u64)
            .ok_or_else(|| bad(format!("{k} missing or not a u64")))
    };
    let seq = num("seq")?;
    let t = num("t")?;
    let prev = map
        .get("prev")
        .and_then(Json::as_str)
        .and_then(chain::unhex::<32>)
        .ok_or_else(|| bad("prev missing or not 64 hex digits"))?;
    let kind = map
        .get("kind")
        .and_then(Json::as_str)
        .ok_or_else(|| bad("kind missing"))?
        .to_owned();
    let rec = match schema_rev(v, &kind, rev) {
        Some(s) => {
            if map.len() != 5 + s.len() {
                return Err(bad(format!("{kind}: wrong set of fields")));
            }
            let mut fields = Vec::with_capacity(s.len());
            for (name, ty) in s {
                let j = map
                    .get(*name)
                    .ok_or_else(|| bad(format!("{kind}: {name} missing")))?;
                fields.push(((*name).to_owned(), to_val(*ty, name, j)?));
            }
            let r = Record {
                v,
                seq,
                t,
                prev,
                kind,
                fields,
            };
            if r.to_line().as_bytes() != line {
                return Err(bad("not in canonical form"));
            }
            r
        }
        None => {
            // An unknown kind: the header must still be canonical.
            let h = header(v, seq, t, &prev, &kind);
            if !line.starts_with(h.as_bytes()) || line.get(h.len()) != Some(&b',') {
                return Err(bad("header not in canonical form"));
            }
            Record {
                v,
                seq,
                t,
                prev,
                kind,
                fields: Vec::new(),
            }
        }
    };
    Ok(rec)
}

/// Cuts `s` to at most `max` bytes at a character boundary.
pub fn clip(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

/// Builders for the bodies of FORMAT.md section 3.
pub mod body {
    use super::{Body, Val};

    fn s(v: &str) -> Val {
        Val::S(v.to_owned())
    }

    fn os(v: Option<&str>) -> Val {
        v.map_or(Val::Null, s)
    }

    fn ou(v: Option<u64>) -> Val {
        v.map_or(Val::Null, Val::U)
    }

    /// `segment` (key and signature are filled by the writer).
    pub fn segment(index: u64, reason: &str, key: Option<&str>) -> Body {
        Body::new(
            "segment",
            vec![Val::U(index), s(reason), os(key), Val::Null],
        )
    }

    /// `checkpoint`.
    pub fn checkpoint(reason: &str, records: u64, key: Option<&str>) -> Body {
        Body::new(
            "checkpoint",
            vec![s(reason), Val::U(records), os(key), Val::Null],
        )
    }

    /// `session`.
    pub fn session(event: &str, api: &str, version: &str, command_text: bool) -> Body {
        Body::new(
            "session",
            vec![s(event), s(api), s(version), Val::B(command_text)],
        )
    }

    /// `gap`.
    pub fn gap(reason: &str, count: Option<u64>, kinds: Vec<String>, detail: &str) -> Body {
        Body::new("gap", vec![s(reason), ou(count), Val::L(kinds), s(detail)])
    }

    /// `key`.
    pub fn key(previous: Option<&str>, current: Option<&str>) -> Body {
        Body::new("key", vec![os(previous), os(current)])
    }

    /// `retention`.
    pub fn retention(through_seq: u64, through_hash: &str, segments: u64, days: u64) -> Body {
        Body::new(
            "retention",
            vec![
                Val::U(through_seq),
                s(through_hash),
                Val::U(segments),
                Val::U(days),
            ],
        )
    }

    /// `pane`.
    pub fn pane(
        event: &str,
        pane: u64,
        tab: Option<u64>,
        window: Option<u64>,
        profile: Option<&str>,
    ) -> Body {
        Body::new(
            "pane",
            vec![s(event), Val::U(pane), ou(tab), ou(window), os(profile)],
        )
    }

    /// `recording`.
    pub fn recording(event: &str, pane: u64, file: &str, bytes: u64) -> Body {
        Body::new(
            "recording",
            vec![s(event), Val::U(pane), s(file), Val::U(bytes)],
        )
    }

    /// `capability` (no source in Phase 4: the plugin API reports no other
    /// plugin's capability use).
    pub fn capability(plugin: &str, capability: &str, count: u64, first: u64, last: u64) -> Body {
        Body::new(
            "capability",
            vec![
                s(plugin),
                s(capability),
                Val::U(count),
                Val::U(first),
                Val::U(last),
            ],
        )
    }

    /// `settings`.
    pub fn settings(
        command_text: bool,
        retention_days: u64,
        redact_patterns: u64,
        recording_profiles: u64,
        recording_max_mb: u64,
        rejected_patterns: u64,
    ) -> Body {
        Body::new(
            "settings",
            vec![
                Val::B(command_text),
                Val::U(retention_days),
                Val::U(redact_patterns),
                Val::U(recording_profiles),
                Val::U(recording_max_mb),
                Val::U(rejected_patterns),
            ],
        )
    }

    /// A finished command.
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct Command {
        /// Pane.
        pub pane: u64,
        /// Tab.
        pub tab: u64,
        /// Window.
        pub window: u64,
        /// The command line after redaction.
        pub command: Option<String>,
        /// Rules that matched.
        pub redacted: Vec<String>,
        /// Directory.
        pub cwd: Option<String>,
        /// Host from OSC 7.
        pub host: Option<String>,
        /// Profile.
        pub profile: Option<String>,
        /// Exit status.
        pub exit: Option<i64>,
        /// Start, ms.
        pub started: Option<u64>,
        /// End, ms.
        pub finished: u64,
        /// Duration.
        pub duration_ms: Option<u64>,
    }

    /// `command`.
    pub fn command(c: &Command) -> Body {
        Body::new(
            "command",
            vec![
                Val::U(c.pane),
                Val::U(c.tab),
                Val::U(c.window),
                os(c.command.as_deref()),
                Val::L(c.redacted.clone()),
                os(c.cwd.as_deref()),
                os(c.host.as_deref()),
                os(c.profile.as_deref()),
                c.exit.map_or(Val::Null, Val::I),
                ou(c.started),
                Val::U(c.finished),
                ou(c.duration_ms),
            ],
        )
    }
}

/// Builders for the bodies of version 2 (FORMAT.md section 3). The kinds
/// both versions share are built with [`body`] and written into a version 2
/// chain as they are ([`Body::at`]).
pub mod body2 {
    use super::{Body, V2, Val};

    fn s(v: &str) -> Val {
        Val::S(v.to_owned())
    }

    fn os(v: Option<&str>) -> Val {
        v.map_or(Val::Null, s)
    }

    fn ou(v: Option<u64>) -> Val {
        v.map_or(Val::Null, Val::U)
    }

    /// Who wrote a run: the `session` fields after `command_text`.
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct Identity {
        /// The run id (16 hex digits).
        pub run: String,
        /// `gui` or `daemon`.
        pub host_kind: String,
        /// The machine's name.
        pub machine: Option<String>,
        /// The local account.
        pub user: Option<String>,
        /// Its uid.
        pub uid: Option<u64>,
        /// The host process.
        pub pid: Option<u64>,
        /// The host program.
        pub exe: Option<String>,
        /// A debug build of the plugin.
        pub dev_build: bool,
        /// `primary` or `secondary`.
        pub instance: String,
        /// The lock holder as its lock file names it (secondary only).
        pub holder: Option<String>,
    }

    /// `session`.
    pub fn session(
        event: &str,
        api: &str,
        version: &str,
        command_text: bool,
        who: &Identity,
    ) -> Body {
        Body::new_v(
            V2,
            "session",
            vec![
                s(event),
                s(api),
                s(version),
                Val::B(command_text),
                s(&who.run),
                s(&who.host_kind),
                os(who.machine.as_deref()),
                os(who.user.as_deref()),
                ou(who.uid),
                ou(who.pid),
                os(who.exe.as_deref()),
                Val::B(who.dev_build),
                s(&who.instance),
                os(who.holder.as_deref()),
            ],
        )
    }

    /// The link of a new chain to the log before it.
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct Link {
        /// The previous log's folder name.
        pub previous: Option<String>,
        /// Its last record's sequence number.
        pub previous_seq: Option<u64>,
        /// Its last record's hash (hex).
        pub previous_hash: Option<String>,
        /// `ok`, `none`, or a short description of what is wrong with it.
        pub previous_state: String,
    }

    impl Link {
        /// No log before this chain.
        pub fn none() -> Self {
            Self {
                previous_state: "none".to_owned(),
                ..Self::default()
            }
        }
    }

    /// `chain`.
    pub fn chain(id: &str, l: &Link) -> Body {
        Body::new_v(
            V2,
            "chain",
            vec![
                s(id),
                os(l.previous.as_deref()),
                ou(l.previous_seq),
                os(l.previous_hash.as_deref()),
                s(&l.previous_state),
            ],
        )
    }

    /// `pane`.
    pub fn pane(
        event: &str,
        run: &str,
        pane: u64,
        tab: Option<u64>,
        window: Option<u64>,
        profile: Option<&str>,
    ) -> Body {
        Body::new_v(
            V2,
            "pane",
            vec![
                s(event),
                s(run),
                Val::U(pane),
                ou(tab),
                ou(window),
                os(profile),
            ],
        )
    }

    /// What is known when a command starts: the `begin` record, and the
    /// first part of the `command` record.
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct Begin {
        /// The run id.
        pub run: String,
        /// Pane, tab, window.
        pub pane: u64,
        /// See `pane`.
        pub tab: u64,
        /// See `pane`.
        pub window: u64,
        /// The pane's command count in this run, from 1.
        pub cmd: u64,
        /// The session's number, for a session pane.
        pub session: Option<u64>,
        /// Names as known when the command started.
        pub session_name: Option<String>,
        /// See `session_name`.
        pub window_title: Option<String>,
        /// See `session_name`.
        pub tab_title: Option<String>,
        /// The command line after redaction.
        pub command: Option<String>,
        /// Rules that matched.
        pub redacted: Vec<String>,
        /// Directory.
        pub cwd: Option<String>,
        /// Host as the shell reported it.
        pub host: Option<String>,
        /// Profile.
        pub profile: Option<String>,
        /// The local account that owns the pane.
        pub user: Option<String>,
        /// Start, ms.
        pub started: u64,
    }

    fn begin_values(b: &Begin) -> Vec<Val> {
        vec![
            s(&b.run),
            Val::U(b.pane),
            Val::U(b.tab),
            Val::U(b.window),
            Val::U(b.cmd),
            ou(b.session),
            os(b.session_name.as_deref()),
            os(b.window_title.as_deref()),
            os(b.tab_title.as_deref()),
            os(b.command.as_deref()),
            Val::L(b.redacted.clone()),
            os(b.cwd.as_deref()),
            os(b.host.as_deref()),
            os(b.profile.as_deref()),
            os(b.user.as_deref()),
            Val::U(b.started),
        ]
    }

    /// How a command ended.
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct End {
        /// `finished`, `superseded`, `pane-exited` or `interrupted`.
        pub state: String,
        /// Exit status.
        pub exit: Option<i64>,
        /// End, ms.
        pub finished: u64,
        /// Duration.
        pub duration_ms: Option<u64>,
        /// `root`, `user:<name>`, `requested` or `root-shell`.
        pub elevated: Option<String>,
        /// The program seen running elevated.
        pub elevated_by: Option<String>,
        /// Which clients typed into the pane before it started.
        pub typed_by: Vec<String>,
    }

    /// Where the output is.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct OutRef {
        /// `stored`, `none`, `off`, `not-matched`, `lost` or `removed`.
        pub state: String,
        /// The frame's id.
        pub frame: Option<String>,
        /// The salted hash of the output (64 hex digits).
        pub hash: Option<String>,
        /// The output file.
        pub file: Option<String>,
        /// Offset in it.
        pub offset: Option<u64>,
        /// Bytes stored.
        pub stored: Option<u64>,
        /// Bytes the command wrote.
        pub bytes: Option<u64>,
        /// Bytes cut between head and tail.
        pub cut: Option<u64>,
        /// Bytes lost.
        pub lost: Option<u64>,
        /// Time on the alternate screen, ms.
        pub fullscreen_ms: Option<u64>,
        /// Redaction rules that fired on the output, as `<rule>:<count>`.
        pub redacted: Vec<String>,
    }

    impl OutRef {
        /// No output stored because storing is off (all this version
        /// writes).
        pub fn off() -> Self {
            Self {
                state: "off".to_owned(),
                frame: None,
                hash: None,
                file: None,
                offset: None,
                stored: None,
                bytes: None,
                cut: None,
                lost: None,
                fullscreen_ms: None,
                redacted: Vec::new(),
            }
        }

        /// No output stored, for `state` (`none`, `not-matched`, `lost`).
        pub fn state(state: &str) -> Self {
            Self {
                state: state.to_owned(),
                ..Self::off()
            }
        }

        fn values(&self) -> Vec<Val> {
            vec![
                s(&self.state),
                os(self.frame.as_deref()),
                os(self.hash.as_deref()),
                os(self.file.as_deref()),
                ou(self.offset),
                ou(self.stored),
                ou(self.bytes),
                ou(self.cut),
                ou(self.lost),
                ou(self.fullscreen_ms),
                Val::L(self.redacted.clone()),
            ]
        }
    }

    /// `begin` (written when a command starts).
    pub fn begin(b: &Begin) -> Body {
        Body::new_v(V2, "begin", begin_values(b))
    }

    /// `command`.
    pub fn command(b: &Begin, e: &End, o: &OutRef) -> Body {
        let mut v = begin_values(b);
        v.extend([
            s(&e.state),
            e.exit.map_or(Val::Null, Val::I),
            Val::U(e.finished),
            ou(e.duration_ms),
            os(e.elevated.as_deref()),
            os(e.elevated_by.as_deref()),
            Val::L(e.typed_by.clone()),
        ]);
        v.extend(o.values());
        Body::new_v(V2, "command", v)
    }

    /// `output`: a slice of a pane without shell integration.
    pub fn output(run: &str, pane: u64, from: u64, to: u64, o: &OutRef) -> Body {
        let mut v = vec![s(run), Val::U(pane), Val::U(from), Val::U(to)];
        v.extend(o.values());
        Body::new_v(V2, "output", v)
    }

    /// `output-retention`: whole output files removed (`reason`: `budget`
    /// or `age`); `folder` is null for the chain's own output folder, else
    /// the folder of an ended secondary instance.
    pub fn output_retention(
        files: u64,
        through_file: &str,
        bytes: u64,
        reason: &str,
        folder: Option<&str>,
    ) -> Body {
        Body::new_v(
            V2,
            "output-retention",
            vec![
                Val::U(files),
                s(through_file),
                Val::U(bytes),
                s(reason),
                os(folder),
            ],
        )
    }

    /// `retention` of version 2: `log` is null for the chain's own
    /// segments, or the folder of the previous log removed whole.
    pub fn retention(
        through_seq: u64,
        through_hash: &str,
        segments: u64,
        days: u64,
        log: Option<&str>,
    ) -> Body {
        Body::new_v(
            V2,
            "retention",
            vec![
                Val::U(through_seq),
                s(through_hash),
                Val::U(segments),
                Val::U(days),
                os(log),
            ],
        )
    }

    /// The output settings a `settings` record of version 2 adds.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct OutputSettings {
        /// Store command output.
        pub capture: bool,
        /// KiB kept per command.
        pub command_kb: u64,
        /// MiB for all stored output.
        pub budget_mb: u64,
        /// Days output is kept.
        pub days: u64,
        /// `marker` or `keep`.
        pub fullscreen: String,
        /// Panes without shell integration are stored as slices.
        pub unmarked: bool,
        /// Encrypt stored output.
        pub encrypt: bool,
    }

    /// `settings` of version 2: the version 1 fields of `base` (a
    /// [`super::body::settings`] body), then `o`.
    pub fn settings(base: &Body, o: &OutputSettings) -> Body {
        let mut v = base.values.clone();
        v.extend([
            Val::B(o.capture),
            Val::U(o.command_kb),
            Val::U(o.budget_mb),
            Val::U(o.days),
            s(&o.fullscreen),
            Val::B(o.unmarked),
            Val::B(o.encrypt),
        ]);
        Body::new_v(V2, "settings", v)
    }

    /// `access` (`event`: `opened` or `closed`; `ended`: how a closed
    /// channel ended).
    pub fn access(
        event: &str,
        client: u64,
        peer: &str,
        admin: bool,
        requests: u64,
        bytes: u64,
        ended: Option<&str>,
    ) -> Body {
        Body::new_v(
            V2,
            "access",
            vec![
                s(event),
                Val::U(client),
                s(peer),
                Val::B(admin),
                Val::U(requests),
                Val::U(bytes),
                os(ended),
            ],
        )
    }

    /// Longest `target` and `jump` of a `remote` record (bytes).
    pub const MAX_TARGET: usize = 300;
    /// Longest `group` of a `remote` record (bytes).
    pub const MAX_GROUP: usize = 64;
    /// Longest `env` of a `remote` record (bytes).
    pub const MAX_ENV: usize = 80;
    /// What `env` starts with: the ssh ran inside this WSL distribution.
    pub const ENV_WSL: &str = "wsl:";
    /// The one `via` this revision writes.
    pub const VIA_SSH: &str = "ssh";
    /// The command marks were sent to the host and loaded there.
    pub const MARKS_INJECTED: &str = "injected";
    /// No marks: the connection is plain.
    pub const MARKS_PLAIN: &str = "plain";
    /// No marks: entries are cut at each Enter.
    pub const MARKS_FALLBACK_ENTER: &str = "fallback-enter";
    /// Every `marks` value.
    pub const MARKS: [&str; 3] = [MARKS_INJECTED, MARKS_PLAIN, MARKS_FALLBACK_ENTER];

    /// Cleaned and cut to `max`; `None` when nothing is left.
    fn tidy(s: Option<&str>, max: usize) -> Option<String> {
        s.map(|x| crate::query::clean(x, max))
            .filter(|x| !x.is_empty())
    }

    /// Whether `s` is a text a `remote` record may hold: not empty, at most
    /// `max` bytes, nothing [`crate::query::clean`] would drop.
    fn text_ok(s: &str, max: usize) -> bool {
        !s.is_empty() && s.len() <= max && crate::query::clean(s, max) == s
    }

    fn env_ok(s: &str) -> bool {
        text_ok(s, MAX_ENV) && s.strip_prefix(ENV_WSL).is_some_and(|d| !d.is_empty())
    }

    fn source_ok(s: &str) -> bool {
        crabitty_plugin_api::id::PluginId::parse(s).is_ok()
    }

    /// What this terminal knows about a pane it opened with ssh: the facts
    /// of the launch (the alias it connected to, the target `ssh -G` gave,
    /// the jump host, the group), never what the host sent.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Via {
        /// The ssh alias (the alias rule of [`crate::remote::alias_ok`]).
        pub alias: String,
        /// `wsl:<distribution>` when the ssh ran inside WSL.
        pub env: Option<String>,
        /// `user@hostname:port` as `ssh -G` gave it.
        pub target: Option<String>,
        /// The jump host.
        pub jump: Option<String>,
        /// The SSH Manager's group of the host when it connected.
        pub group: Option<String>,
        /// [`MARKS_INJECTED`], [`MARKS_PLAIN`] or [`MARKS_FALLBACK_ENTER`].
        pub marks: String,
        /// The id of the plugin that opened the pane.
        pub source: String,
    }

    impl Via {
        /// The facts of a pane, cleaned of control and direction-changing
        /// characters and cut to their bounds. `None` when the alias, the
        /// marks, the source or a given `env` is not one a `remote` record
        /// may hold (it would not decode).
        pub fn new(
            alias: &str,
            env: Option<&str>,
            target: Option<&str>,
            jump: Option<&str>,
            group: Option<&str>,
            marks: &str,
            source: &str,
        ) -> Option<Self> {
            if !crate::remote::alias_ok(alias) || !MARKS.contains(&marks) || !source_ok(source) {
                return None;
            }
            let env = match env {
                None => None,
                Some(e) => {
                    let e = tidy(Some(e), MAX_ENV)?;
                    if !env_ok(&e) {
                        return None;
                    }
                    Some(e)
                }
            };
            Some(Self {
                alias: alias.to_owned(),
                env,
                target: tidy(target, MAX_TARGET),
                jump: tidy(jump, MAX_TARGET),
                group: tidy(group, MAX_GROUP),
                marks: marks.to_owned(),
                source: source.to_owned(),
            })
        }

        /// The WSL distribution, when the ssh ran inside WSL.
        pub fn wsl(&self) -> Option<&str> {
            self.env.as_deref()?.strip_prefix(ENV_WSL)
        }
    }

    /// A `remote` record: [`Via`] beside one command (`cmd` > 0, written
    /// right after its `begin`) or one slice (`cmd` 0, `from` its start,
    /// written right after its `output`).
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Remote {
        /// The run.
        pub run: String,
        /// The pane.
        pub pane: u64,
        /// The command's count; 0 for a slice.
        pub cmd: u64,
        /// The slice's start (ms); `None` for a command.
        pub from: Option<u64>,
        /// What this terminal knows.
        pub via: Via,
        /// The local command this one ran under, when it is nested.
        pub parent_cmd: Option<u64>,
    }

    /// Why a `remote` record does not decode (the field at fault).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct RemoteError(pub &'static str);

    impl std::fmt::Display for RemoteError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "not a valid remote record: {}", self.0)
        }
    }

    impl std::error::Error for RemoteError {}

    impl Remote {
        /// The record the writer appends right after `b`'s `begin` record
        /// (`b.cmd` is at least 1, as every `begin` has).
        pub fn after_begin(b: &Begin, via: &Via, parent_cmd: Option<u64>) -> Self {
            Self {
                run: b.run.clone(),
                pane: b.pane,
                cmd: b.cmd,
                from: None,
                via: via.clone(),
                parent_cmd,
            }
        }

        /// The record the writer appends right after a slice's `output`
        /// record (`run`, `pane` and `from` as that record has them).
        pub fn after_slice(run: &str, pane: u64, from: u64, via: &Via) -> Self {
            Self {
                run: run.to_owned(),
                pane,
                cmd: 0,
                from: Some(from),
                via: via.clone(),
                parent_cmd: None,
            }
        }

        /// The body to append.
        pub fn body(&self) -> Body {
            let v = &self.via;
            Body::new_v(
                V2,
                "remote",
                vec![
                    s(&self.run),
                    Val::U(self.pane),
                    Val::U(self.cmd),
                    ou(self.from),
                    s(VIA_SSH),
                    s(&v.alias),
                    os(v.env.as_deref()),
                    os(v.target.as_deref()),
                    os(v.jump.as_deref()),
                    os(v.group.as_deref()),
                    s(&v.marks),
                    ou(self.parent_cmd),
                    s(&v.source),
                ],
            )
        }

        /// Reads a `remote` record strictly: exactly its fields in their
        /// order, each within its bound and of its form. Everything in it
        /// is still untrusted text to a reader.
        pub fn decode(r: &super::Record) -> Result<Self, RemoteError> {
            let e = RemoteError;
            if r.v != V2 || r.kind != "remote" {
                return Err(e("kind"));
            }
            let names: Vec<&str> = r.fields.iter().map(|(n, _)| n.as_str()).collect();
            let want: Vec<&str> = super::REMOTE.iter().map(|(n, _)| *n).collect();
            if names != want {
                return Err(e("fields"));
            }
            let opt_s = |n: &'static str| -> Result<Option<&str>, RemoteError> {
                match r.get(n) {
                    Some(Val::S(x)) => Ok(Some(x.as_str())),
                    Some(Val::Null) => Ok(None),
                    _ => Err(e(n)),
                }
            };
            let opt_u = |n: &'static str| -> Result<Option<u64>, RemoteError> {
                match r.get(n) {
                    Some(Val::U(x)) => Ok(Some(*x)),
                    Some(Val::Null) => Ok(None),
                    _ => Err(e(n)),
                }
            };
            let run = r
                .str("run")
                .filter(|x| crate::runinfo::is_run_id(x))
                .ok_or(e("run"))?;
            let pane = r.u64("pane").ok_or(e("pane"))?;
            let cmd = r.u64("cmd").ok_or(e("cmd"))?;
            let from = opt_u("from")?;
            if (cmd == 0) != from.is_some() {
                return Err(e("from"));
            }
            if r.str("via") != Some(VIA_SSH) {
                return Err(e("via"));
            }
            let alias = r
                .str("alias")
                .filter(|a| crate::remote::alias_ok(a))
                .ok_or(e("alias"))?;
            let env = opt_s("env")?;
            if env.is_some_and(|x| !env_ok(x)) {
                return Err(e("env"));
            }
            let target = opt_s("target")?;
            if target.is_some_and(|x| !text_ok(x, MAX_TARGET)) {
                return Err(e("target"));
            }
            let jump = opt_s("jump")?;
            if jump.is_some_and(|x| !text_ok(x, MAX_TARGET)) {
                return Err(e("jump"));
            }
            let group = opt_s("group")?;
            if group.is_some_and(|x| !text_ok(x, MAX_GROUP)) {
                return Err(e("group"));
            }
            let marks = r
                .str("marks")
                .filter(|m| MARKS.contains(m))
                .ok_or(e("marks"))?;
            let parent_cmd = opt_u("parent_cmd")?;
            let source = r
                .str("source")
                .filter(|x| source_ok(x))
                .ok_or(e("source"))?;
            Ok(Self {
                run: run.to_owned(),
                pane,
                cmd,
                from,
                via: Via {
                    alias: alias.to_owned(),
                    env: env.map(str::to_owned),
                    target: target.map(str::to_owned),
                    jump: jump.map(str::to_owned),
                    group: group.map(str::to_owned),
                    marks: marks.to_owned(),
                    source: source.to_owned(),
                },
                parent_cmd,
            })
        }

        /// Reads a `remote` record's line ([`super::parse_line`], then
        /// [`Remote::decode`]).
        pub fn from_line(line: &[u8]) -> Result<Self, RemoteError> {
            let r = super::parse_line(line).map_err(|_| RemoteError("line"))?;
            Self::decode(&r)
        }
    }

    /// `remote`.
    pub fn remote(r: &Remote) -> Body {
        r.body()
    }

    /// A `nested` record: the command `cmd` of a pane ran under its
    /// command `parent_cmd` (written right after the entry's `begin`).
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Nested {
        /// The run.
        pub run: String,
        /// The pane.
        pub pane: u64,
        /// The entry's count (at least 1).
        pub cmd: u64,
        /// The count of the command it ran under (at least 1, not `cmd`).
        pub parent_cmd: u64,
    }

    /// Why a `nested` record does not decode (the field at fault).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct NestedError(pub &'static str);

    impl std::fmt::Display for NestedError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "not a valid nested record: {}", self.0)
        }
    }

    impl std::error::Error for NestedError {}

    impl Nested {
        /// The record written right after `b`'s `begin`: `b` ran under the
        /// pane's command `parent_cmd`. `None` when either count is 0 or
        /// they are the same.
        pub fn under(b: &Begin, parent_cmd: u64) -> Option<Self> {
            (b.cmd > 0 && parent_cmd > 0 && parent_cmd != b.cmd).then(|| Self {
                run: b.run.clone(),
                pane: b.pane,
                cmd: b.cmd,
                parent_cmd,
            })
        }

        /// The body to append.
        pub fn body(&self) -> Body {
            Body::new_v(
                V2,
                "nested",
                vec![
                    s(&self.run),
                    Val::U(self.pane),
                    Val::U(self.cmd),
                    Val::U(self.parent_cmd),
                ],
            )
        }

        /// Reads a `nested` record strictly: exactly its fields in their
        /// order, the run a run id, both counts at least 1 and different.
        pub fn decode(r: &super::Record) -> Result<Self, NestedError> {
            let e = NestedError;
            if r.v != V2 || r.kind != "nested" {
                return Err(e("kind"));
            }
            let names: Vec<&str> = r.fields.iter().map(|(n, _)| n.as_str()).collect();
            let want: Vec<&str> = super::NESTED.iter().map(|(n, _)| *n).collect();
            if names != want {
                return Err(e("fields"));
            }
            let run = r
                .str("run")
                .filter(|x| crate::runinfo::is_run_id(x))
                .ok_or(e("run"))?;
            let pane = r.u64("pane").ok_or(e("pane"))?;
            let cmd = r.u64("cmd").filter(|c| *c > 0).ok_or(e("cmd"))?;
            let parent_cmd = r
                .u64("parent_cmd")
                .filter(|c| *c > 0 && *c != cmd)
                .ok_or(e("parent_cmd"))?;
            Ok(Self {
                run: run.to_owned(),
                pane,
                cmd,
                parent_cmd,
            })
        }
    }

    /// `nested`.
    pub fn nested(n: &Nested) -> Body {
        n.body()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_and_parses_every_kind() {
        let bodies = vec![
            body::segment(3, "size", Some(&"ab".repeat(32))),
            body::checkpoint("periodic", 12, None),
            body::session("start", "1.0.0-draft.1", "0.0.0", true),
            body::settings(true, 90, 2, 0, 64, 1),
            body::command(&body::Command {
                pane: 1,
                tab: 2,
                window: 3,
                command: Some("echo \"hi\"\n\u{1b}".into()),
                redacted: vec!["env-assignment".into()],
                exit: Some(-1),
                finished: 5,
                ..Default::default()
            }),
            body::pane("opened", 4, Some(1), None, Some("bash")),
            body::gap("events-lost", Some(7), vec!["commands".into()], "x"),
            body::key(None, Some(&"cd".repeat(32))),
            body::retention(9, &"00".repeat(32), 2, 90),
            body::recording("start", 1, "a.cast", 0),
            body::capability("p", "fs.read", 1, 2, 3),
        ];
        for b in bodies {
            let r = Record::new(42, 1_700_000_000_000, [1; 32], &b);
            let line = r.to_line();
            assert_eq!(parse_line(line.as_bytes()), Ok(r.clone()), "{line}");
            assert!(!line.contains('\n'));
        }
    }

    #[test]
    fn writes_and_parses_every_kind_of_version_2() {
        let begin = body2::Begin {
            run: "0123456789abcdef".into(),
            pane: 3,
            tab: 1,
            window: 2,
            cmd: 1,
            command: Some("sudo -i".into()),
            started: 5,
            ..Default::default()
        };
        let end = body2::End {
            state: "finished".into(),
            exit: Some(0),
            finished: 9,
            ..Default::default()
        };
        let out = body2::OutRef {
            hash: Some("ab".repeat(32)),
            ..body2::OutRef::off()
        };
        let who = body2::Identity {
            run: "0123456789abcdef".into(),
            host_kind: "gui".into(),
            instance: "secondary".into(),
            holder: Some("pid 7".into()),
            ..Default::default()
        };
        let mut bodies = vec![
            body2::session("start", "1.2.0", "0.1.0", true, &who),
            body2::chain("fedcba9876543210", &body2::Link::default()),
            body2::pane("opened", "0123456789abcdef", 3, Some(1), None, None),
            body2::begin(&begin),
            body2::command(&begin, &end, &out),
            body2::output("0123456789abcdef", 3, 1, 2, &body2::OutRef::off()),
            body2::output_retention(2, "out-0001", 9, "age", None),
            body2::access("opened", 1, "local", false, 0, 0, None),
            body2::retention(1, &"00".repeat(32), 1, 90, Some("log")),
            body2::settings(
                &body::settings(true, 90, 0, 0, 64, 0),
                &body2::OutputSettings {
                    capture: true,
                    command_kb: 1024,
                    budget_mb: 2048,
                    days: 90,
                    fullscreen: "marker".into(),
                    unmarked: true,
                    encrypt: true,
                },
            ),
            body2::remote(&body2::Remote::after_begin(
                &begin,
                &body2::Via::new(
                    "web1",
                    None,
                    Some("alice@web1:22"),
                    None,
                    Some("acme"),
                    body2::MARKS_INJECTED,
                    "io.example.ssh",
                )
                .expect("valid facts"),
                None,
            )),
            body2::nested(&body2::Nested::under(&begin, 7).expect("an entry")),
        ];
        for shared in [
            body::segment(0, "start", None),
            body::checkpoint("seal", 1, None),
            body::gap("x", None, vec![], ""),
            body::key(None, None),
            body::recording("stop", 1, "a.cast", 3),
        ] {
            bodies.push(shared.at(V2).expect("shared kind"));
        }
        let seen: Vec<&str> = bodies.iter().map(|b| b.kind).collect();
        for (k, _) in KINDS_V2 {
            assert!(seen.contains(k), "{k} has no builder");
        }
        for b in bodies {
            let r = Record::new(42, 1_700_000_000_000, [1; 32], &b);
            let line = r.to_line();
            assert!(line.starts_with("{\"v\":2,"), "{line}");
            assert_eq!(parse_line(line.as_bytes()), Ok(r.clone()), "{line}");
        }
        // Kinds whose fields differ between the versions do not convert.
        assert!(body::session("start", "a", "b", true).at(V2).is_none());
        assert!(body::command(&body::Command::default()).at(V2).is_none());
        assert!(body::settings(true, 1, 0, 0, 1, 0).at(V2).is_none());
        assert!(body::retention(1, &"00".repeat(32), 1, 1).at(V2).is_none());
        assert!(schema_v(V2, "capability").is_none());
    }

    #[test]
    fn rejects_non_canonical_and_wrong_shapes() {
        let r = Record::new(0, 1, chain::GENESIS, &body::gap("x", None, vec![], ""));
        let line = r.to_line();
        // Spaces, reordered fields, duplicated keys, extra fields.
        for bad_line in [
            line.replace(",\"t\"", ", \"t\""),
            line.replace(
                "\"reason\":\"x\",\"count\":null",
                "\"count\":null,\"reason\":\"x\"",
            ),
            line.replace("}", ",\"seq\":0}"),
            line.replace("}", ",\"extra\":1}"),
            line.replace("\"count\":null", "\"count\":-1"),
            line.replace("\"v\":1", "\"v\":3"),
            line.replace("\"prev\":\"00", "\"prev\":\"0"),
            "[]".into(),
            "{".into(),
        ] {
            assert!(parse_line(bad_line.as_bytes()).is_err(), "{bad_line}");
        }
        assert!(matches!(
            parse_line(line.replace("\"v\":1", "\"v\":3").as_bytes()),
            Err(ParseError::Version(_))
        ));
        // A version 2 record of a kind both versions share reads as such.
        let v2 = parse_line(line.replace("\"v\":1", "\"v\":2").as_bytes()).unwrap();
        assert_eq!((v2.v, v2.kind.as_str()), (V2, "gap"));
        // A version 2 command needs the version 2 fields.
        let c1 = Record::new(
            0,
            1,
            chain::GENESIS,
            &body::command(&body::Command::default()),
        );
        assert!(parse_line(c1.to_line().replace("\"v\":1", "\"v\":2").as_bytes()).is_err());
        // Unknown kinds: canonical header only.
        let unknown = format!(
            "{{\"v\":1,\"seq\":1,\"t\":2,\"prev\":\"{}\",\"kind\":\"later\",\"x\":1}}",
            "0".repeat(64)
        );
        let p = parse_line(unknown.as_bytes()).unwrap();
        assert!(!p.known());
        assert_eq!(clip("aé", 2), "a");
    }
}
