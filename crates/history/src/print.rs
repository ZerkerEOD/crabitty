//! What the history command prints: a table for people, JSON lines for
//! programs, and stored output as text.
//!
//! - Stored output is never written as stored: [`replay_to_text`] replays
//!   it in a terminal of its own with nothing connected
//!   (`crabitty_core::views::replay`) and keeps only its text, with SGR
//!   colours when they are asked for (a terminal with colours allowed,
//!   [`colours_allowed`]), plain text otherwise. No title, clipboard,
//!   link, bell, screen switch or query can pass.
//! - Every string printed, this computer's own included, is cleaned of
//!   C0 and C1 control characters and of the invisible and
//!   direction-changing characters ([`shown`]); tabs and line breaks
//!   inside one value become spaces.
//! - JSON lines are objects with their keys in a fixed order, `"v":1`
//!   first, and a `"type"`; text a program in a pane or a remote host can
//!   choose is listed by key in `"untrusted"`. Characters a JSON reader
//!   would hand back as controls are written as `\u` escapes, so the line
//!   is harmless on a terminal too.

use std::ffi::OsStr;
use std::fmt::Write as _;

use crabitty_core::views as cv;
use crabitty_plugin_audit_log::clock::LocalTime;
use crabitty_plugin_audit_log::pager::RowId;
use crabitty_plugin_audit_log::query::{self, PaneSummary, Row, RowKind};
use crabitty_plugin_audit_log::remote::{self, LOCAL, SERVICE};

/// The JSON lines' version.
pub const SCHEMA_VERSION: u32 = 1;
/// The width of a row when standard output is not a terminal.
pub const PIPE_WIDTH: usize = 160;
/// The narrowest width a table is laid out at.
pub const MIN_WIDTH: usize = 40;
/// Characters of the place column at most.
pub const WHERE_CHARS: usize = 28;
/// Characters of one value printed at most.
pub const MAX_VALUE_CHARS: usize = 4096;
/// Characters of the command line of the command a row ran inside, in
/// JSON at most (as the History tab's Details shows it).
pub const INSIDE_CHARS: usize = 128;
/// The width stored output is replayed at when its width is unknown.
pub const DEFAULT_COLS: u16 = 80;

// ----------------------------------------------------------- colours

/// Whether colours are printed: standard output is a terminal, `NO_COLOR`
/// is not set (to anything) and `TERM` is not `dumb`.
pub fn colours_allowed(is_terminal: bool, no_color: Option<&OsStr>, term: Option<&OsStr>) -> bool {
    is_terminal && no_color.is_none() && term.is_none_or(|t| t != "dumb")
}

/// [`colours_allowed`] from this process's environment.
pub fn colours_from_env(is_terminal: bool) -> bool {
    colours_allowed(
        is_terminal,
        std::env::var_os("NO_COLOR").as_deref(),
        std::env::var_os("TERM").as_deref(),
    )
}

/// The console made ready for coloured rows (Windows: its
/// virtual-terminal output mode, through the workspace's own console
/// code; given back as it was when dropped). Elsewhere nothing changes.
#[derive(Debug)]
pub struct Console {
    colours: bool,
    #[cfg(windows)]
    saved: Option<crabitty_pty::console::ConsoleModes>,
}

impl Console {
    /// Colours when `wanted` and the console can show them; on Windows a
    /// console that cannot is left as it is and gets plain text.
    pub fn prepare(wanted: bool) -> Self {
        #[cfg(windows)]
        {
            use crabitty_pty::console;
            if !wanted {
                return Self {
                    colours: false,
                    saved: None,
                };
            }
            let Ok(m) = console::save() else {
                return Self {
                    colours: false,
                    saved: None,
                };
            };
            // Only the output mode changes: the sequences acted on.
            let want = console::ConsoleModes {
                input: m.input,
                output: m.raw().output,
            };
            match console::restore(&want) {
                Ok(()) => Self {
                    colours: true,
                    saved: Some(m),
                },
                Err(_) => Self {
                    colours: false,
                    saved: None,
                },
            }
        }
        #[cfg(not(windows))]
        {
            Self { colours: wanted }
        }
    }

    /// Whether colours are printed.
    pub fn colours(&self) -> bool {
        self.colours
    }

    /// The end of a line: a carriage return too where the console's
    /// output mode was changed (it then moves down without returning).
    pub fn line_end(&self) -> &'static str {
        #[cfg(windows)]
        {
            if self.saved.is_some() {
                return "\r\n";
            }
        }
        "\n"
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        #[cfg(windows)]
        if let Some(m) = self.saved.take() {
            let _ = crabitty_pty::console::restore(&m);
        }
    }
}

// ----------------------------------------------------------- cleaning

/// Whether a character may be printed: no control character (C0, DEL,
/// C1) and no invisible or direction-changing character.
pub fn shown(c: char) -> bool {
    let mut b = [0u8; 4];
    !c.is_control()
        && !crabitty_core::plugin_ui::is_hidden_format(c)
        && !query::clean(c.encode_utf8(&mut b), 4).is_empty()
}

/// A value as printed: tabs and line breaks become spaces, every other
/// character that is not [`shown`] is dropped, at most `max` characters
/// with `…` as the last when cut.
pub fn clean(s: &str, max: usize) -> String {
    let mut out = String::new();
    let mut n = 0usize;
    let mut cut = false;
    for c in s.chars() {
        let c = if matches!(c, '\t' | '\n' | '\r') {
            ' '
        } else {
            c
        };
        if !shown(c) {
            continue;
        }
        if n == max {
            cut = true;
            break;
        }
        out.push(c);
        n += 1;
    }
    if cut && max > 0 {
        out.pop();
        out.push('\u{2026}');
    }
    out
}

fn width_of(s: &str) -> usize {
    s.chars().count()
}

/// `s` cut to `w` characters (with `…` when cut), then padded.
fn fit(s: &str, w: usize) -> String {
    let n = width_of(s);
    if n <= w {
        format!("{s}{}", " ".repeat(w - n))
    } else if w == 0 {
        String::new()
    } else {
        let mut t: String = s.chars().take(w - 1).collect();
        t.push('\u{2026}');
        t
    }
}

// ----------------------------------------------------- stored output

/// Only text and SGR sequences of replayed bytes kept, every character
/// checked again ([`shown`]), carriage returns dropped; SGR only when
/// `colours` (then a reset closes the text).
fn keep_text(bytes: &[u8], colours: bool) -> String {
    let s = String::from_utf8_lossy(bytes);
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    let mut sgr = false;
    while let Some(c) = it.next() {
        if c == '\x1b' {
            if it.peek() == Some(&'[') {
                it.next();
                let mut params = String::new();
                let mut fin = None;
                while let Some(&p) = it.peek() {
                    if p.is_ascii_digit() || p == ';' || p == ':' {
                        params.push(p);
                        it.next();
                    } else {
                        fin = Some(p);
                        it.next();
                        break;
                    }
                }
                if fin == Some('m') && colours && params.len() <= 64 {
                    out.push_str("\x1b[");
                    out.push_str(&params);
                    out.push('m');
                    sgr = true;
                }
            }
            continue;
        }
        if c == '\n' {
            out.push('\n');
        } else if c != '\r' && shown(c) {
            out.push(c);
        }
    }
    if sgr {
        out.push_str("\x1b[0m");
    }
    out
}

/// Stored output (as the program wrote it, at `cols` columns) as text:
/// replayed in a terminal of its own with nothing connected, then only
/// its text kept, with SGR colours when `colours`. The stored bytes never
/// reach the result as they are.
pub fn output_text(out: &cv::Output, colours: bool) -> String {
    let r = cv::replay::replay_output(out, &cv::replay::ReplayLimits::default());
    keep_text(&r.bytes, colours)
}

/// `bytes` of stored output as text, at [`DEFAULT_COLS`] columns (see
/// [`output_text`]).
pub fn replay_to_text(bytes: &[u8], colours: bool) -> String {
    output_text(
        &cv::Output {
            bytes: bytes.to_vec(),
            cols: DEFAULT_COLS,
            cut_before: 0,
            tail: None,
        },
        colours,
    )
}

/// Stored bytes as base64 (standard alphabet, padded): only ever inside a
/// JSON string, where no terminal acts on them.
pub fn base64(b: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(b.len().div_ceil(3) * 4);
    for c in b.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for (i, shift) in [18u32, 12, 6, 0].into_iter().enumerate() {
            if i <= c.len() {
                out.push(char::from(A[((n >> shift) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

// ---------------------------------------------------------- ids

/// A row's full id: its source and its id in the source
/// (`local|…`, `service|…`, `host:<alias>|…`).
pub fn full_id(source: &str, row_id: &str) -> String {
    format!("{source}|{row_id}")
}

/// The source and the row id of a full id; `None` for anything else.
pub fn parse_full_id(id: &str) -> Option<(String, String)> {
    if id.len() > 512 || id.chars().any(char::is_control) {
        return None;
    }
    let (source, row) = id.split_once('|')?;
    let ok = source == LOCAL
        || source == SERVICE
        || source.strip_prefix("host:").is_some_and(remote::alias_ok);
    (ok && RowId::parse(row).is_some()).then(|| (source.to_owned(), row.to_owned()))
}

/// A row's short handle: `w` (this computer's windows) or `s` (its
/// sessions) or `<alias>/`, then `<run>:` for a chain of a second
/// instance or `v1:` for the first log, then segment and line
/// (`w3.17`, `prox1/0.5`). `None` when the id is not a position.
pub fn handle_of(source: &str, row_id: &str) -> Option<String> {
    let r = RowId::parse(row_id)?;
    let prefix = match source {
        LOCAL => "w".to_owned(),
        SERVICE => "s".to_owned(),
        s => format!("{}/", s.strip_prefix("host:")?),
    };
    let chain = match r.chain.as_str() {
        "log2" => String::new(),
        "log" => "v1:".to_owned(),
        c => format!("{}:", c.strip_prefix("log2@")?),
    };
    Some(format!("{prefix}{chain}{}.{}", r.seg, r.line))
}

/// The source and row id a handle or a full id names; `None` for anything
/// else.
pub fn parse_handle(h: &str) -> Option<(String, String)> {
    if h.contains('|') {
        return parse_full_id(h);
    }
    if h.len() > 300 || h.chars().any(char::is_control) {
        return None;
    }
    let (source, rest) = if let Some((alias, rest)) = h.split_once('/') {
        if !remote::alias_ok(alias) {
            return None;
        }
        (format!("host:{alias}"), rest)
    } else if let Some(rest) = h.strip_prefix('w') {
        (LOCAL.to_owned(), rest)
    } else {
        (SERVICE.to_owned(), h.strip_prefix('s')?)
    };
    let (chain, pos) = match rest.split_once(':') {
        Some(("v1", p)) => ("log".to_owned(), p),
        Some((run, p)) => (format!("log2@{run}"), p),
        None => ("log2".to_owned(), rest),
    };
    let (seg, line) = pos.split_once('.')?;
    let id = format!("local|{chain}|{seg}|{line}");
    RowId::parse(&id).map(|_| (source, id))
}

// ---------------------------------------------------------- words

/// A source as people name it in a row.
pub fn source_word(source: &str) -> String {
    match source {
        LOCAL => "window".to_owned(),
        SERVICE => "sessions".to_owned(),
        s => clean(s.strip_prefix("host:").unwrap_or(s), 64),
    }
}

/// A source's title.
pub fn source_title(source: &str, service_host: Option<&str>) -> String {
    match (source, service_host) {
        (LOCAL, _) => "Windows on this computer".to_owned(),
        (SERVICE, Some(h)) => format!("Sessions on {}", clean(h, 64)),
        (SERVICE, None) => "Sessions on this computer".to_owned(),
        (s, _) => clean(s.strip_prefix("host:").unwrap_or(s), 255),
    }
}

/// Where a row ran, short: the source, then the session, tab and host
/// it names.
pub fn where_of(source: &str, r: &Row) -> String {
    let mut p = vec![source_word(source)];
    if let Some(s) = &r.session_name {
        p.push(clean(s, 32));
    } else if let Some(t) = &r.tab_title {
        p.push(clean(t, 32));
    }
    if let Some(v) = &r.via {
        p.push(clean(&v.alias, 64));
    } else if let Some(h) = &r.host {
        p.push(clean(h, 64));
    }
    p.join(" \u{203a} ")
}

/// The command column: the badge of the command the row ran inside
/// (`query::parent_badge`, as the History tab shows it) in brackets
/// first, then the command line.
fn command_cell(r: &Row) -> String {
    let line = clean(
        r.command
            .as_deref()
            .or(r.text.as_deref())
            .unwrap_or("(command text not stored)"),
        MAX_VALUE_CHARS,
    );
    match &r.parent {
        Some(p) => format!("[{}] {line}", clean(&query::parent_badge(p), 32)),
        None => line,
    }
}

fn exit_word(r: &Row) -> String {
    match (r.kind, r.exit) {
        (RowKind::Running, _) => "running".to_owned(),
        (_, Some(e)) => e.to_string(),
        _ => "-".to_owned(),
    }
}

fn duration_word(r: &Row) -> String {
    match r.ended {
        Some(e) if e >= r.at => cv::replay::duration_text(e - r.at),
        _ => String::new(),
    }
}

// ----------------------------------------------------------- the table

/// One row of the table: its handle (or full id), and the row.
#[derive(Clone, Debug)]
pub struct Line<'a> {
    /// What `show` takes.
    pub handle: String,
    /// The source.
    pub source: &'a str,
    /// The row.
    pub row: &'a Row,
}

/// The table: a header, then one line per row (time in local time, where
/// it ran, exit status, duration, command), laid out in `width` columns;
/// colours (dim handles, red failures) only when `colours`.
pub fn table(
    lines: &[Line<'_>],
    local: &LocalTime,
    now_ms: u64,
    width: usize,
    colours: bool,
    nl: &str,
) -> String {
    let width = width.max(MIN_WIDTH);
    let handle_w = lines
        .iter()
        .map(|l| width_of(&l.handle))
        .max()
        .unwrap_or(2)
        .clamp(2, 40);
    let rows: Vec<[String; 5]> = lines
        .iter()
        .map(|l| {
            [
                clean(&local.short(l.row.at, now_ms), 32),
                clean(&where_of(l.source, l.row), WHERE_CHARS),
                exit_word(l.row),
                duration_word(l.row),
                command_cell(l.row),
            ]
        })
        .collect();
    let col = |i: usize, head: &str| {
        rows.iter()
            .map(|r| width_of(&r[i]))
            .max()
            .unwrap_or(0)
            .max(width_of(head))
    };
    let (tw, ww, ew, dw) = (
        col(0, "TIME"),
        col(1, "WHERE"),
        col(2, "EXIT"),
        col(3, "TOOK"),
    );
    let fixed = handle_w + tw + ww + ew + dw + 10;
    let cw = width.saturating_sub(fixed).max(8);
    let mut s = String::new();
    let _ = write!(
        s,
        "{}  {}  {}  {}  {}  COMMAND{nl}",
        fit("ID", handle_w),
        fit("TIME", tw),
        fit("WHERE", ww),
        fit("EXIT", ew),
        fit("TOOK", dw),
    );
    for (l, r) in lines.iter().zip(&rows) {
        let failed = l.row.exit.is_some_and(|e| e != 0);
        let (dim, red, off) = if colours {
            ("\x1b[2m", if failed { "\x1b[31m" } else { "" }, "\x1b[0m")
        } else {
            ("", "", "")
        };
        let cmd = fit(&r[4], cw);
        let _ = write!(
            s,
            "{dim}{}{off}  {}  {}  {red}{}{off}  {}  {}{nl}",
            fit(&clean(&l.handle, 40), handle_w),
            fit(&r[0], tw),
            fit(&r[1], ww),
            fit(&r[2], ew),
            fit(&r[3], dw),
            cmd.trim_end(),
        );
    }
    s
}

// ------------------------------------------------------------ JSON

/// A JSON string of `s` that is harmless on a terminal: cleaned first,
/// then DEL, C1 and invisible or direction-changing characters written as
/// `\u` escapes (JSON already escapes C0).
pub fn json_string(s: &str) -> String {
    let v = serde_json::Value::String(s.to_owned()).to_string();
    let mut out = String::with_capacity(v.len());
    for c in v.chars() {
        let n = c as u32;
        if n == 0x7F || (0x80..0xA0).contains(&n) || (!c.is_ascii() && !shown(c)) {
            let mut buf = [0u16; 2];
            for unit in c.encode_utf16(&mut buf) {
                let _ = write!(out, "\\u{unit:04x}");
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// One JSON object written key by key, in order.
#[derive(Debug)]
pub struct Obj {
    s: String,
    first: bool,
}

impl Default for Obj {
    fn default() -> Self {
        Self::new()
    }
}

impl Obj {
    /// An empty object.
    pub fn new() -> Self {
        Self {
            s: "{".to_owned(),
            first: true,
        }
    }

    /// An object that starts `"v":1,"type":<t>`.
    pub fn line(t: &str) -> Self {
        let mut o = Self::new();
        o.raw("v", &SCHEMA_VERSION.to_string());
        o.text("type", t);
        o
    }

    /// A key with JSON text as its value.
    pub fn raw(&mut self, k: &str, json: &str) -> &mut Self {
        if !self.first {
            self.s.push(',');
        }
        self.first = false;
        self.s.push_str(&json_string(k));
        self.s.push(':');
        self.s.push_str(json);
        self
    }

    /// A text value, cleaned ([`clean`]).
    pub fn text(&mut self, k: &str, v: &str) -> &mut Self {
        self.raw(k, &json_string(&clean(v, usize::MAX)))
    }

    /// A text of several lines (stored output as text): each line cleaned,
    /// the line breaks kept.
    pub fn lines(&mut self, k: &str, v: Option<&str>) -> &mut Self {
        match v {
            Some(v) => {
                let t: Vec<String> = v.split('\n').map(|l| clean(l, usize::MAX)).collect();
                self.raw(k, &json_string(&t.join("\n")))
            }
            None => self.raw(k, "null"),
        }
    }

    /// A text value or `null`.
    pub fn opt(&mut self, k: &str, v: Option<&str>) -> &mut Self {
        match v {
            Some(v) => self.text(k, v),
            None => self.raw(k, "null"),
        }
    }

    /// A number or `null`.
    pub fn num<N: ToString>(&mut self, k: &str, v: Option<N>) -> &mut Self {
        match v {
            Some(n) => self.raw(k, &n.to_string()),
            None => self.raw(k, "null"),
        }
    }

    /// A boolean.
    pub fn flag(&mut self, k: &str, v: bool) -> &mut Self {
        self.raw(k, if v { "true" } else { "false" })
    }

    /// A list of texts.
    pub fn list(&mut self, k: &str, v: &[&str]) -> &mut Self {
        let items: Vec<String> = v
            .iter()
            .map(|x| json_string(&clean(x, usize::MAX)))
            .collect();
        self.raw(k, &format!("[{}]", items.join(",")))
    }

    /// The object's text.
    pub fn done(&mut self) -> String {
        let mut s = std::mem::take(&mut self.s);
        s.push('}');
        s
    }
}

fn kind_word(k: RowKind) -> &'static str {
    match k {
        RowKind::Command => "command",
        RowKind::Running => "running",
        RowKind::Session => "session",
        RowKind::Gap => "gap",
    }
}

/// The keys of a row a program in a pane or a host can choose.
pub const ROW_UNTRUSTED: &[&str] = &[
    "command", "cwd", "host", "user", "session", "window", "tab", "excerpt", "text", "inside",
];

/// A row's fields as a JSON object, in their fixed order.
fn row_fields(o: &mut Obj, source: &str, title: &str, handle: Option<&str>, r: &Row) {
    o.text("id", &full_id(source, &r.id))
        .opt("handle", handle)
        .text("source", source)
        .text("source_title", title)
        .text("kind", kind_word(r.kind))
        .num("at", Some(r.at))
        .num("ended", r.ended)
        .num("exit", r.exit)
        .opt("state", r.state.as_deref())
        .text("run", &r.run)
        .num("pane", Some(r.pane))
        .num("cmd", Some(r.cmd))
        .opt("command", r.command.as_deref())
        .opt("cwd", r.cwd.as_deref())
        .opt("host", r.host.as_deref())
        .opt("user", r.user.as_deref())
        .opt("session", r.session_name.as_deref())
        .opt("window", r.window_title.as_deref())
        .opt("tab", r.tab_title.as_deref())
        .opt("elevated", r.elevated.as_deref())
        .opt("elevated_by", r.elevated_by.as_deref());
    match &r.out {
        Some(x) => {
            let j = Obj::new()
                .text("state", &x.state)
                .num("bytes", x.bytes)
                .num("stored", x.stored)
                .num("cut", x.cut)
                .num("lost", x.lost)
                .done();
            o.raw("output", &j);
        }
        None => {
            o.raw("output", "null");
        }
    }
    o.opt("excerpt", r.excerpt.as_deref())
        .opt("text", r.text.as_deref());
    match &r.via {
        Some(v) => {
            let j = Obj::new()
                .text("alias", &v.alias)
                .opt("target", v.target.as_deref())
                .opt("group", v.group.as_deref())
                .done();
            o.raw("via", &j);
        }
        None => {
            o.raw("via", "null");
        }
    }
    // The command this one ran inside: its count in the pane and its
    // command line, shortened and cleaned.
    match &r.parent {
        Some(p) => {
            let j = Obj::new()
                .num("cmd", Some(p.cmd))
                .opt(
                    "command",
                    p.command
                        .as_deref()
                        .map(|c| clean(c, INSIDE_CHARS))
                        .as_deref(),
                )
                .done();
            o.raw("inside", &j);
        }
        None => {
            o.raw("inside", "null");
        }
    }
}

/// `{"v":1,"type":"row",…}`: one search row of `source` (titled `title`).
pub fn json_row(source: &str, title: &str, handle: Option<&str>, r: &Row) -> String {
    let mut o = Obj::line("row");
    row_fields(&mut o, source, title, handle, r);
    o.list("untrusted", ROW_UNTRUSTED).done()
}

/// `{"v":1,"type":"source",…}`: how a source stood (`state`: `done`,
/// `failed`, `unreachable`, `key-changed`, `not-running`).
pub fn json_source(id: &str, title: &str, state: &str, message: Option<&str>) -> String {
    Obj::line("source")
        .text("id", id)
        .text("title", title)
        .text("state", state)
        .opt("message", message)
        .list("untrusted", &[])
        .done()
}

/// `{"v":1,"type":"note",…}`: a sentence about the search.
pub fn json_note(message: &str) -> String {
    Obj::line("note").text("message", message).done()
}

/// `{"v":1,"type":"end",…}`: the last line (`next` is always `null`: a
/// cursor does not outlive the command).
pub fn json_end(rows: usize, truncated: bool) -> String {
    Obj::line("end")
        .num("rows", Some(rows))
        .raw("next", "null")
        .flag("truncated", truncated)
        .done()
}

/// `{"v":1,"error":{"name":…,"message":…}}`.
pub fn json_error(name: &str, message: &str) -> String {
    let e = Obj::new()
        .text("name", name)
        .text("message", message)
        .done();
    let mut o = Obj::new();
    o.raw("v", &SCHEMA_VERSION.to_string());
    o.raw("error", &e).done()
}

/// A details field's value as text (times local).
pub fn field_text(v: &crabitty_plugin_rpc::views::FieldValue, local: &LocalTime) -> String {
    use crabitty_plugin_rpc::views::FieldValue as F;
    match v {
        F::Text(t) => clean(t, MAX_VALUE_CHARS),
        F::Time(t) => local.full(*t),
        F::DurationMs(d) => cv::replay::duration_text(*d),
        F::Exit(e) => e.to_string(),
    }
}

/// What a record's details hold, for [`json_details`] and the text form.
#[derive(Clone, Debug)]
pub struct Shown<'a> {
    /// The source.
    pub source: &'a str,
    /// The details.
    pub details: &'a remote::DetailsView,
    /// Stored output as text, when asked for and readable.
    pub output_text: Option<&'a str>,
    /// Why there is no output text.
    pub output_note: Option<&'a str>,
    /// The stored bytes (only for `--raw-output`).
    pub output_raw: Option<&'a [u8]>,
}

/// `{"v":1,"type":"details",…}`.
pub fn json_details(d: &Shown<'_>, local: &LocalTime) -> String {
    let verdict = match d.details.verdict {
        remote::Verdict::Verified => "verified",
        remote::Verdict::NotSignedYet => "not-signed-yet",
        remote::Verdict::Failed(_) => "failed",
    };
    let fields: Vec<String> = d
        .details
        .fields
        .iter()
        .map(|(l, v)| {
            Obj::new()
                .text("label", l)
                .text("value", &field_text(v, local))
                .done()
        })
        .collect();
    let mut o = Obj::line("details");
    o.text("id", &full_id(d.source, &d.details.row.id))
        .num("seq", Some(d.details.seq))
        .text("verified", verdict)
        .text("verdict", &d.details.verdict_text)
        .raw("fields", &format!("[{}]", fields.join(",")))
        .lines("output_text", d.output_text)
        .opt("output_note", d.output_note);
    if let Some(b) = d.output_raw {
        o.raw("output_b64", &json_string(&base64(b)));
    }
    o.list("untrusted", &["fields", "output_text"]).done()
}

/// `{"v":1,"type":"pane",…}`: a pane with history.
pub fn json_pane(source: &str, p: &PaneSummary) -> String {
    Obj::line("pane")
        .text("source", source)
        .text("run", &p.run)
        .num("pane", Some(p.pane))
        .opt("session", p.session_name.as_deref())
        .opt("window", p.window_title.as_deref())
        .opt("tab", p.tab_title.as_deref())
        .opt("host", p.host.as_deref())
        .num("first", Some(p.first))
        .num("last", Some(p.last))
        .num("count", Some(p.count))
        .list("untrusted", &["session", "window", "tab", "host"])
        .done()
}

/// `{"v":1,"type":"host",…}`: a marked computer (`state`: `unchecked`, or
/// after a check `ready`, `key-changed` or a reach word such as
/// `offline`).
pub fn json_host(
    alias: &str,
    group: Option<&str>,
    env: Option<&str>,
    tags: &[&str],
    state: &str,
    message: Option<&str>,
) -> String {
    Obj::line("host")
        .text("alias", alias)
        .opt("group", group)
        .opt("env", env)
        .list("tags", tags)
        .text("state", state)
        .opt("message", message)
        .list("untrusted", &[])
        .done()
}

#[cfg(test)]
mod tests;
