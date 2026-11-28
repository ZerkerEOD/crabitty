//! Stored output and plugin text made into bytes that are safe to feed to
//! a view tab's display terminal (`docs/specs/plugins.md` 22.3, 22.4).
//!
//! Bytes a plugin gives are attacker-controlled. They are replayed in two
//! stages: [`replay_output`] parses them in a throw-away [`Terminal`] with
//! nothing connected (replies discarded, clipboard denied, no reports, no
//! link schemes, the smallest string caps, events never read), then keeps
//! only the text and colours of its grid through
//! [`crate::restore::styled_rows`]. So the result is printable text, SGR
//! sequences, CR and LF: it cannot set a title, touch the clipboard, make a
//! link, raise a notification, ring the bell, answer a query, switch
//! screens or resize. [`only_text_and_sgr`] checks exactly that.
//!
//! Around it the host writes its own lines (block headers, hits, details),
//! and only those carry OSC 133 prompt marks, so prompt navigation and
//! "select command output" work in the tab. Every piece of plugin text the
//! host writes goes through [`clean`], which drops control characters, so
//! a command line or a badge cannot inject a sequence.
//!
//! These functions are plain and `Send`: parsing megabytes is meant to run
//! off the UI thread; nothing here starts a thread.

use std::fmt::Write as _;
use std::ops::Range;
use std::time::Duration;

use crabitty_vt_core::config::{
    ClipboardAccess, ClipboardPolicy, EngineRole, ImageLimits, ReportPolicy,
};
use crabitty_vt_core::{Config, Limits, Screen, Size, Terminal};

use super::{Block, BlockDetails, Body, FieldValue, Hit, Hits, Output, Tone};
use crate::shown_time::ShownZone;

/// The line shown when stored output ends on the alternate screen.
pub const FULL_SCREEN_NOTE: &str = "(a full-screen program was running: its screen is not shown)";

/// How much of stored output one replay keeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReplayLimits {
    /// Rows of the throw-away terminal's screen.
    pub rows: u16,
    /// Scrollback rows kept at most.
    pub scrollback_rows: u32,
    /// Scrollback cells kept at most (fewer rows when the output is wide).
    pub scrollback_cells: u64,
    /// The throw-away terminal's scrollback memory cap, bytes.
    pub scrollback_bytes: u64,
    /// Bytes of the head, and of the tail, parsed at most.
    pub part_bytes: usize,
    /// Bytes of replayed text of the head, and of the tail, at most; over
    /// it, rows are dropped from the front and counted.
    pub text_bytes: usize,
}

impl Default for ReplayLimits {
    fn default() -> Self {
        Self {
            rows: 50,
            scrollback_rows: 5_000,
            scrollback_cells: 1_000_000,
            scrollback_bytes: 16 << 20,
            part_bytes: super::limits::OUTPUT_BYTES,
            text_bytes: 4 << 20,
        }
    }
}

/// Stored output made safe to show.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Replayed {
    /// Text, SGR, CR and LF only; every row ends with CR LF.
    pub bytes: Vec<u8>,
    /// Rows of the head and the tail not shown (evicted beyond the
    /// scrollback limit, cleared, or over the text limit).
    pub rows_not_shown: u64,
    /// The head or the tail ended on the alternate screen.
    pub alternate: bool,
}

/// The engine configuration of a terminal with nothing connected: replies
/// discarded, clipboard denied, every report off, no link schemes, string
/// payloads at their smallest caps (titles, notifications, clipboard and
/// image sequences are dropped while parsed), images at their smallest
/// limits.
fn sealed_config(cols: u16, rows: u16, history_rows: u32, history_bytes: u64) -> Config {
    Config {
        size: Size::new(cols.max(1), rows.max(1)),
        limits: Limits {
            scrollback_rows: history_rows,
            scrollback_max_bytes: history_bytes,
            osc_max_bytes: 256,
            dcs_max_bytes: 64,
            apc_max_bytes: 64,
            title_max_bytes: 16,
            title_stack_depth: 0,
            hyperlink_uri_max_bytes: 16,
            hyperlinks_max: 16,
            replies_max_bytes: 256,
            events_max: 16,
            clipboard_requests_max: 0,
            cwd_max_bytes: 16,
            notification_max_bytes: 16,
            images: ImageLimits {
                max_payload_bytes: 1 << 10,
                max_dimension: 1,
                max_pixels: 1,
                max_memory_bytes: 1 << 20,
                max_images: 1,
                max_placements: 1,
            },
            ..Limits::default()
        },
        role: EngineRole::Mirror,
        clipboard: ClipboardPolicy {
            write: ClipboardAccess::Deny,
            read: ClipboardAccess::Deny,
        },
        reports: ReportPolicy {
            rectangle_checksum: false,
            title_report: false,
            color_query: false,
            size_report: false,
        },
        hyperlink_schemes: Vec::new(),
        ..Config::default()
    }
}

/// One replayed part (the head or the tail).
struct Part {
    text: Vec<u8>,
    not_shown: u64,
    alternate: bool,
}

fn replay_part(input: &[u8], cols: u16, limits: &ReplayLimits) -> Part {
    let input = &input[..input.len().min(limits.part_bytes)];
    let by_cells =
        u32::try_from(limits.scrollback_cells / u64::from(cols.max(1))).unwrap_or(u32::MAX);
    let history = limits.scrollback_rows.min(by_cells);
    let rows = limits.rows.max(1);
    let mut t = Terminal::new(sealed_config(cols, rows, history, limits.scrollback_bytes));
    t.advance(input);
    // Events and replies are never read: the terminal is dropped here.
    let alternate = t.active_screen() == Screen::Alternate;
    if alternate {
        // Abort an unfinished sequence (CAN), then back to the primary
        // screen without clearing it (mode 47 reset leaves any of the
        // alternate-screen modes).
        if !t.at_ground() {
            t.advance(b"\x18");
        }
        t.advance(b"\x1b[?47l");
    }
    let mut text = if t.active_screen() == Screen::Primary {
        let max = usize::try_from(history)
            .unwrap_or(usize::MAX)
            .saturating_add(usize::from(rows));
        crate::restore::styled_rows(&t, max)
    } else {
        Vec::new()
    };
    let mut not_shown = t.primary_grid().oldest_row_id().0;
    if text.len() > limits.text_bytes {
        let from = text.len() - limits.text_bytes;
        let cut = text[from..]
            .windows(2)
            .position(|w| w == b"\r\n")
            .map_or(text.len(), |p| from + p + 2);
        not_shown += text[..cut].iter().filter(|&&b| b == b'\n').count() as u64;
        text.drain(..cut);
    }
    Part {
        text,
        not_shown,
        alternate,
    }
}

fn push_part(out: &mut Replayed, p: Part) {
    if p.not_shown > 0 {
        let lines = if p.not_shown == 1 {
            "1 earlier line".to_owned()
        } else {
            format!("{} earlier lines", p.not_shown)
        };
        push_dim(&mut out.bytes, &format!("··· {lines} not shown ···"));
    }
    out.bytes.extend_from_slice(&p.text);
    if p.alternate {
        push_dim(&mut out.bytes, FULL_SCREEN_NOTE);
    }
    out.rows_not_shown = out.rows_not_shown.saturating_add(p.not_shown);
    out.alternate |= p.alternate;
}

/// Stored output as text and colours: the head (and the tail) parsed each
/// in a throw-away terminal of `cols` columns (read with
/// [`super::limits::cols`]) with nothing connected, and only the rows of
/// its primary screen and scrollback kept. A first dim line says how much
/// was not stored before (`cut_before`); a dim line between head and tail
/// says how much was not stored between them; a part with rows beyond the
/// limits starts with a dim line counting them; a part that ends on the
/// alternate screen ends with [`FULL_SCREEN_NOTE`].
#[must_use]
pub fn replay_output(out: &Output, limits: &ReplayLimits) -> Replayed {
    let cols = super::limits::cols(out.cols);
    let mut r = Replayed::default();
    if out.cut_before > 0 {
        push_dim(&mut r.bytes, &not_stored(out.cut_before));
    }
    let head = replay_part(&out.bytes, cols, limits);
    push_part(&mut r, head);
    if let Some(t) = &out.tail {
        push_dim(&mut r.bytes, &not_stored(t.skipped));
        let tail = replay_part(&t.bytes, cols, limits);
        push_part(&mut r, tail);
    }
    r
}

fn not_stored(n: u64) -> String {
    format!("··· {} not stored ···", size_text(n))
}

/// A size people read: "1 byte", "512 bytes", "3.2 KiB", "1.5 MiB",
/// "2.0 GiB".
#[must_use]
pub fn size_text(n: u64) -> String {
    const K: u64 = 1024;
    #[allow(clippy::cast_precision_loss)]
    let f = |unit: u64| n as f64 / unit as f64;
    match n {
        1 => "1 byte".to_owned(),
        n if n < K => format!("{n} bytes"),
        n if n < K * K => format!("{:.1} KiB", f(K)),
        n if n < K * K * K => format!("{:.1} MiB", f(K * K)),
        _ => format!("{:.1} GiB", f(K * K * K)),
    }
}

/// A duration people read: "350 ms" under a second, then as notifications
/// show it ("42s", "3m 05s", "2h 03m").
#[must_use]
pub fn duration_text(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else {
        crate::notify::format_duration(Duration::from_millis(ms))
    }
}

/// Plugin text as the host writes it into a view: control characters and
/// the invisible format characters that reorder or hide text dropped.
/// Everything the host writes around plugin text passes through here.
#[must_use]
pub fn clean(s: &str) -> String {
    s.chars().filter(|c| !super::dropped(*c)).collect()
}

/// `s` cut to `max` characters, `…` as the last one when cut.
fn fit(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_owned();
    }
    if max == 0 {
        return String::new();
    }
    let mut out: String = s.chars().take(max - 1).collect();
    out.push(crate::plugin_ui::ELLIPSIS);
    out
}

/// One dim line of host text.
fn push_dim(out: &mut Vec<u8>, text: &str) {
    out.extend_from_slice(b"\x1b[2m");
    out.extend_from_slice(clean(text).as_bytes());
    out.extend_from_slice(b"\x1b[m\r\n");
}

/// The palette colour of a tone (indexed, so themes apply).
fn tone_colour(t: Tone) -> Option<u8> {
    match t {
        Tone::Normal => None,
        Tone::Accent => Some(6),
        Tone::Warning => Some(3),
        Tone::Error => Some(1),
    }
}

/// The SGR that starts bold text in a tone's colour.
fn bold(s: &mut String, tone: Tone) {
    s.push_str("\x1b[1");
    if let Some(c) = tone_colour(tone) {
        let _ = write!(s, ";3{c}");
    }
    s.push('m');
}

/// The host's header line of a block, without its line end: the start time
/// in local time (dim), the command in bold in the tone's colour, then dim:
/// the exit status when not 0, the duration, the badges and the detail (cut
/// so the line fits `width` columns when it can, left out when fewer than
/// 8 columns are left).
#[must_use]
pub fn block_header(b: &Block, zone: &ShownZone, width: u16) -> Vec<u8> {
    let w = usize::from(width.max(1));
    let mut s = String::new();
    let mut used = 0usize;
    if let Some(t) = b.started.and_then(|ms| zone.text_ms(ms)) {
        let _ = write!(s, "\x1b[2m{t}\x1b[m  ");
        used += t.chars().count() + 2;
    }
    let command = clean(&b.command);
    bold(&mut s, b.tone);
    s.push_str(&command);
    s.push_str("\x1b[m");
    used += command.chars().count();
    let mut quiet: Vec<String> = Vec::new();
    if let Some(e) = b.exit.filter(|e| *e != 0) {
        quiet.push(format!("exit {e}"));
    }
    if let (Some(a), Some(z)) = (b.started, b.ended)
        && z >= a
    {
        quiet.push(duration_text(z - a));
    }
    for badge in &b.badges {
        quiet.push(format!("[{}]", clean(badge)));
    }
    if let Some(d) = &b.detail {
        let taken: usize = quiet.iter().map(|q| q.chars().count() + 3).sum();
        let room = w.saturating_sub(used % w + 2 + taken);
        if room >= 8 {
            quiet.push(fit(&clean(d), room));
        }
    }
    if !quiet.is_empty() {
        let _ = write!(s, "  \x1b[2m{}\x1b[m", quiet.join(" · "));
    }
    s.into_bytes()
}

/// A block's body as text and colours: stored output replayed
/// ([`replay_output`]), plain lines as they are, a missing body as one dim
/// line.
#[must_use]
pub fn replay_body(body: &Body, limits: &ReplayLimits) -> Vec<u8> {
    match body {
        Body::Output(o) => replay_output(o, limits).bytes,
        Body::Lines(lines) => {
            let mut out = Vec::new();
            for l in lines {
                out.extend_from_slice(clean(l).as_bytes());
                out.extend_from_slice(b"\r\n");
            }
            out
        }
        Body::Missing(why) => {
            let mut out = Vec::new();
            push_dim(&mut out, why);
            out
        }
    }
}

/// The host's prompt marks around a header and a replayed body: `OSC
/// 133;A`, the header, CR LF, `OSC 133;C`, the body, `OSC 133;D` with the
/// exit status when known. The next block's `A` lands on the row of this
/// `D`, as a shell's next prompt does.
#[must_use]
pub fn frame_block(header: &[u8], body: &[u8], exit: Option<i32>) -> Vec<u8> {
    let mut out = Vec::with_capacity(header.len() + body.len() + 40);
    out.extend_from_slice(b"\x1b]133;A\x1b\\");
    out.extend_from_slice(header);
    out.extend_from_slice(b"\r\n\x1b]133;C\x1b\\");
    out.extend_from_slice(body);
    match exit {
        Some(e) => out.extend_from_slice(format!("\x1b]133;D;{e}\x1b\\").as_bytes()),
        None => out.extend_from_slice(b"\x1b]133;D\x1b\\"),
    }
    out
}

/// One block as the tab shows it: [`block_header`] and [`replay_body`] in
/// the host's prompt marks ([`frame_block`]).
#[must_use]
pub fn replay_block(b: &Block, zone: &ShownZone, width: u16) -> Vec<u8> {
    let body = replay_body(&b.body, &ReplayLimits::default());
    frame_block(&block_header(b, zone, width), &body, b.exit)
}

/// Search hits as the tab shows them, two rows each: the title in bold in
/// the tone's colour with its badges, then dim and indented the detail,
/// the time and the excerpt; both cut to `width`. Also the rows each hit
/// occupies, counted from 0, so the window can mark the selected hit with
/// a highlight without feeding the pane again.
#[must_use]
pub fn replay_hits(h: &Hits, zone: &ShownZone, width: u16) -> (Vec<u8>, Vec<Range<usize>>) {
    replay_hits_from(&h.hits, 0, zone, width)
}

/// [`replay_hits`] of `hits` written after `first_row` rows (a further
/// page appended to a list).
#[must_use]
pub fn replay_hits_from(
    hits: &[Hit],
    first_row: usize,
    zone: &ShownZone,
    width: u16,
) -> (Vec<u8>, Vec<Range<usize>>) {
    let w = usize::from(width.max(1));
    let mut out = Vec::new();
    let mut rows = Vec::with_capacity(hits.len());
    let mut m = Measure::new(width);
    for hit in hits {
        let marks: String = hit
            .badges
            .iter()
            .map(|b| format!(" [{}]", clean(b)))
            .collect();
        let marks = fit(&marks, w / 2);
        let title = fit(
            &clean(&hit.title),
            w.saturating_sub(marks.chars().count()).max(1),
        );
        let mut s = String::new();
        bold(&mut s, hit.tone);
        s.push_str(&title);
        s.push_str("\x1b[m");
        if !marks.is_empty() {
            let _ = write!(s, "\x1b[2m{marks}\x1b[m");
        }
        s.push_str("\r\n");
        let mut second: Vec<String> = Vec::new();
        if let Some(d) = &hit.detail {
            second.push(clean(d));
        }
        if let Some(t) = hit.at.and_then(|ms| zone.text_ms(ms)) {
            second.push(t);
        }
        if let Some(e) = &hit.excerpt {
            second.push(clean(e));
        }
        let second = fit(&second.join(" · "), w.saturating_sub(2));
        if second.is_empty() {
            s.push_str("\r\n");
        } else {
            let _ = write!(s, "  \x1b[2m{second}\x1b[m\r\n");
        }
        let start = first_row + m.rows();
        let end = first_row + m.feed(s.as_bytes());
        rows.push(start..end);
        out.extend_from_slice(s.as_bytes());
    }
    (out, rows)
}

/// A field's value as people read it.
fn field_text(v: &FieldValue, zone: &ShownZone) -> String {
    match v {
        FieldValue::Text(t) => clean(t),
        FieldValue::Time(ms) => zone.text_ms_or_unknown(*ms),
        FieldValue::DurationMs(ms) => duration_text(*ms),
        FieldValue::Exit(e) => e.to_string(),
    }
}

/// A block's details as the tab shows them: the title in bold, a blank
/// line, one "label: value" row per field (times local, durations as
/// people read them), and when there are actions a blank line and one
/// numbered row each ("1  Copy command"), the numbers the window binds to
/// digits.
#[must_use]
pub fn replay_details(d: &BlockDetails, zone: &ShownZone) -> Vec<u8> {
    let mut s = String::new();
    let _ = write!(s, "\x1b[1m{}\x1b[m\r\n\r\n", clean(&d.title));
    for (label, value) in &d.fields {
        let _ = write!(
            s,
            "\x1b[2m{}:\x1b[m {}\r\n",
            clean(label),
            field_text(value, zone)
        );
    }
    if !d.actions.is_empty() {
        s.push_str("\r\n");
        for (i, (_, label)) in d.actions.iter().enumerate() {
            let _ = write!(s, "\x1b[1m{}\x1b[m  {}\r\n", i + 1, clean(label));
        }
    }
    s.into_bytes()
}

/// Counts the rows bytes take in a display terminal of a given width: the
/// same engine, one row high, no scrollback; the cursor's row id is the
/// count. Feed whole lines (ending with CR LF).
pub struct Measure {
    t: Terminal,
}

impl Measure {
    /// A measure for a display `width` columns wide.
    #[must_use]
    pub fn new(width: u16) -> Self {
        Self {
            t: Terminal::new(sealed_config(width, 1, 0, 0)),
        }
    }

    /// Feeds `bytes`; returns the rows fed so far.
    pub fn feed(&mut self, bytes: &[u8]) -> usize {
        self.t.advance(bytes);
        self.rows()
    }

    /// The rows fed so far (a row the cursor is in the middle of counts).
    #[must_use]
    pub fn rows(&self) -> usize {
        let c = self.t.cursor();
        let id = self.t.grid().active_row_id(c.row).0;
        let partial = u64::from(c.col > 0 || c.pending_wrap);
        usize::try_from(id.saturating_add(partial)).unwrap_or(usize::MAX)
    }
}

/// The rows `bytes` take in a display terminal `width` columns wide.
#[must_use]
pub fn count_rows(bytes: &[u8], width: u16) -> usize {
    Measure::new(width).feed(bytes)
}

/// Whether `bytes` are only printable text, SGR sequences (`ESC [`
/// digits, `;` and `:`, `m`), CR and LF: what [`replay_output`] promises.
#[must_use]
pub fn only_text_and_sgr(bytes: &[u8]) -> bool {
    check(bytes, false)
}

/// [`only_text_and_sgr`], and the host's own prompt marks (`OSC 133;A`,
/// `;C`, `;D` with an optional exit status, ended by `ESC \`): what
/// [`replay_block`] promises.
#[must_use]
pub fn only_text_sgr_and_marks(bytes: &[u8]) -> bool {
    check(bytes, true)
}

fn check(bytes: &[u8], marks: bool) -> bool {
    let Ok(s) = std::str::from_utf8(bytes) else {
        return false;
    };
    if s.chars()
        .any(|c| c.is_control() && !matches!(c, '\r' | '\n' | '\x1b'))
    {
        return false;
    }
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] != 0x1b {
            i += 1;
            continue;
        }
        match b.get(i + 1) {
            Some(b'[') => {
                let mut j = i + 2;
                while j < b.len() && (b[j].is_ascii_digit() || b[j] == b';' || b[j] == b':') {
                    j += 1;
                }
                if b.get(j) != Some(&b'm') {
                    return false;
                }
                i = j + 1;
            }
            Some(b']') if marks => {
                let rest = &b[i + 2..];
                let Some(end) = rest.windows(2).position(|w| w == b"\x1b\\") else {
                    return false;
                };
                if !is_mark(&rest[..end]) {
                    return false;
                }
                i += 2 + end + 2;
            }
            _ => return false,
        }
    }
    true
}

fn is_mark(body: &[u8]) -> bool {
    match body {
        b"133;A" | b"133;C" | b"133;D" => true,
        _ => body.strip_prefix(b"133;D;").is_some_and(|n| {
            let digits = n.strip_prefix(b"-").unwrap_or(n);
            !digits.is_empty() && digits.len() <= 10 && digits.iter().all(u8::is_ascii_digit)
        }),
    }
}
