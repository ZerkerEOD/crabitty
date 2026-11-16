//! Records as lines (FORMAT.md sections 2 and 3): a table of kinds and
//! their fields drives both the writer and the strict parser, and a parsed
//! record of a known kind must re-encode to exactly its line (canonical
//! form), so two verifiers cannot read one line two ways.

use serde_json::Value as Json;

use crate::chain::{self, Hash};

/// Format version.
pub const VERSION: u64 = 1;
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

/// Every kind of FORMAT.md section 3 with its fields in order.
pub const KINDS: &[(&str, &[(&str, Ty)])] = &[
    (
        "segment",
        &[
            ("index", Ty::U),
            ("reason", Ty::S),
            ("key", Ty::Key),
            ("sig", Ty::Sig),
        ],
    ),
    (
        "checkpoint",
        &[
            ("reason", Ty::S),
            ("records", Ty::U),
            ("key", Ty::Key),
            ("sig", Ty::Sig),
        ],
    ),
    (
        "session",
        &[
            ("event", Ty::S),
            ("api", Ty::S),
            ("version", Ty::S),
            ("command_text", Ty::B),
        ],
    ),
    (
        "settings",
        &[
            ("command_text", Ty::B),
            ("retention_days", Ty::U),
            ("redact_patterns", Ty::U),
            ("recording_profiles", Ty::U),
            ("recording_max_mb", Ty::U),
            ("rejected_patterns", Ty::U),
        ],
    ),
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
    (
        "gap",
        &[
            ("reason", Ty::S),
            ("count", Ty::OptU),
            ("kinds", Ty::L),
            ("detail", Ty::S),
        ],
    ),
    ("key", &[("previous", Ty::Key), ("current", Ty::Key)]),
    (
        "retention",
        &[
            ("removed_through_seq", Ty::U),
            ("removed_through_hash", Ty::Hash),
            ("segments", Ty::U),
            ("days", Ty::U),
        ],
    ),
    (
        "recording",
        &[
            ("event", Ty::S),
            ("pane", Ty::U),
            ("file", Ty::S),
            ("bytes", Ty::U),
        ],
    ),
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

/// The fields of a known kind.
pub fn schema(kind: &str) -> Option<&'static [(&'static str, Ty)]> {
    KINDS.iter().find(|(k, _)| *k == kind).map(|(_, f)| *f)
}

/// Whether records of `kind` are signed.
pub fn is_signed(kind: &str) -> bool {
    matches!(kind, "segment" | "checkpoint")
}

/// One record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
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
    /// Kind (one of [`KINDS`]).
    pub kind: &'static str,
    /// Values in schema order.
    pub values: Vec<Val>,
}

impl Body {
    /// A body of `kind` from values in schema order.
    ///
    /// # Panics
    /// When `kind` is unknown or the values do not fit its schema: a bug
    /// in this crate, never input.
    pub fn new(kind: &'static str, values: Vec<Val>) -> Self {
        let s = schema(kind).expect("known kind");
        assert_eq!(s.len(), values.len(), "{kind}: field count");
        for ((name, ty), v) in s.iter().zip(&values) {
            assert!(fits(*ty, v), "{kind}.{name}: {v:?} is not {ty:?}");
        }
        Self { kind, values }
    }

    /// The value of a field.
    pub fn get(&self, name: &str) -> Option<&Val> {
        let s = schema(self.kind)?;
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
        (Ty::Hash, Val::S(s)) => chain::unhex::<32>(s).is_some(),
        (Ty::Key, Val::Null) | (Ty::Sig, Val::Null) => true,
        (Ty::Key, Val::S(s)) => chain::unhex::<32>(s).is_some(),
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

fn header(seq: u64, t: u64, prev: &Hash, kind: &str) -> String {
    let mut out = String::with_capacity(160);
    out.push_str("{\"v\":");
    out.push_str(&VERSION.to_string());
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
        let s = schema(body.kind).unwrap_or(&[]);
        Self {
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
        let mut out = header(self.seq, self.t, &self.prev, &self.kind);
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

    /// Whether the kind is one of [`KINDS`].
    pub fn known(&self) -> bool {
        schema(&self.kind).is_some()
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
    /// `v` is not [`VERSION`].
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
        (Ty::OptU | Ty::OptI | Ty::OptS | Ty::Key | Ty::Sig, Json::Null) => Val::Null,
        (Ty::U | Ty::OptU, Json::Number(n)) => Val::U(n.as_u64().ok_or_else(wrong)?),
        (Ty::OptI, Json::Number(n)) => Val::I(n.as_i64().ok_or_else(wrong)?),
        (Ty::S | Ty::OptS | Ty::Hash | Ty::Key | Ty::Sig, Json::String(s)) => Val::S(s.clone()),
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
    if line.len() > MAX_LINE {
        return Err(ParseError::TooLong(line.len()));
    }
    let j: Json = serde_json::from_slice(line).map_err(|e| bad(e.to_string()))?;
    let Json::Object(map) = j else {
        return Err(bad("not an object"));
    };
    let v = map.get("v").ok_or_else(|| bad("no v"))?;
    if v.as_u64() != Some(VERSION) {
        return Err(ParseError::Version(v.clone()));
    }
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
    let rec = match schema(&kind) {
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
            let h = header(seq, t, &prev, &kind);
            if !line.starts_with(h.as_bytes()) || line.get(h.len()) != Some(&b',') {
                return Err(bad("header not in canonical form"));
            }
            Record {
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
            line.replace("\"v\":1", "\"v\":2"),
            line.replace("\"prev\":\"00", "\"prev\":\"0"),
            "[]".into(),
            "{".into(),
        ] {
            assert!(parse_line(bad_line.as_bytes()).is_err(), "{bad_line}");
        }
        assert!(matches!(
            parse_line(line.replace("\"v\":1", "\"v\":2").as_bytes()),
            Err(ParseError::Version(_))
        ));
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
