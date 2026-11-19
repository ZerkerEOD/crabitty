//! `--startup-trace` (ADR 0117; format from report 17): versioned JSON
//! Lines on the monotonic clock (`CLOCK_MONOTONIC` on Linux, QPC on
//! Windows), buffered in memory and written at the end of startup.
//!
//! `t0` comes from the `<ENV_PREFIX>_TRACE_T0_NS` environment variable set
//! by the benchmark harness ([`t0_env_var`]); without it, from the process
//! start time (`/proc/self/stat` on Linux, at clock-tick resolution).
//!
//! Marks (names never change meaning; new ones may be added): `main`,
//! `config_loaded`, `toolkit_init`, `pty_spawned`, `window_realized`,
//! `gpu_context_ready`, `primary_font_ready`, `first_frame_submitted`,
//! `first_frame_presented`, `first_pty_output`, `first_content_submitted`,
//! `first_content_presented`, `font_discovery_done`, `config_watch_started`;
//! Phase 3 (`docs/specs/daily-driver.md` 19.1, all after the first frame):
//! `ipc_listening`, `ipc_request_received`, `window_mapped`,
//! `profiles_detected`, `themes_listed`; Phase 4 (`docs/specs/plugins.md`
//! 4.1 and 13.1, all after the first frame): `plugin_index_loaded`,
//! `plugin_runtime_ready`, `plugin_activated` (field `plugin`).
//!
//! [`first_frame_presented`] tells, without tracing enabled, whether a
//! window of this process has presented its first frame: the plugin host
//! refuses to start before that (plugins spec 4.1).
//!
//! Late marks: a mark recorded after [`finish`] wrote the trace is
//! appended to the same sink as one more `mark` line at once (at most
//! [`MAX_LATE_MARKS`] per process, later ones are dropped), so events that
//! happen long after start-up (a second launch through IPC, detection)
//! still reach the trace. The summary line stays where it was.
//!
//! Output, one JSON object per line:
//!
//! ```text
//! {"v":1,"kind":"header","app_version":"0.0.0","profile":"release","os":"linux","t0_source":"env","t0_ns":6377155301000,...}
//! {"v":1,"kind":"mark","name":"main","t_ns":6377155325000}
//! {"v":1,"kind":"mark","name":"config_loaded","t_ns":6377155400000,"cached":true}
//! {"v":1,"kind":"summary","cold_start_ns":120000000,"metric":"first_content_presented - t0"}
//! ```
//!
//! Every mark is stored as an [`Instant`] and converted to nanoseconds on
//! the trace clock when the trace is written, through one anchor pair
//! (an `Instant` and the clock value read next to it). Linux reads the
//! anchor itself; on Windows the shell supplies it with
//! [`set_clock_anchor`] (the core has no `unsafe` to call
//! `QueryPerformanceCounter`); without one, times are relative to
//! [`init`] and the header says `"t0_source":"init"`.

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

/// Where the trace goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TraceSink {
    /// Standard error.
    Stderr,
    /// A file (created or truncated).
    File(PathBuf),
}

/// An extra field on a mark (`"cached":true`, `"frame":1`,
/// `"thread":"pty"`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    /// A boolean.
    Bool(&'static str, bool),
    /// An integer.
    Int(&'static str, i64),
    /// A string.
    Str(&'static str, &'static str),
}

/// The environment variable carrying the harness's spawn time in ns.
pub fn t0_env_var() -> String {
    format!("{}_TRACE_T0_NS", crabitty_brand::ENV_PREFIX)
}

#[derive(Clone, Copy, Debug)]
enum When {
    At(Instant),
    Ns(u64),
}

#[derive(Debug)]
struct Mark {
    name: &'static str,
    when: When,
    fields: Vec<Field>,
}

#[derive(Debug, Default)]
struct State {
    marks: Vec<Mark>,
    info: Vec<(&'static str, String)>,
    anchor: Option<(Instant, u64)>,
    finished: bool,
    /// Marks appended after `finish`.
    late: usize,
}

/// Most marks appended after [`finish`] (our choice: bounds the file a
/// long-running instance appends to).
pub const MAX_LATE_MARKS: usize = 256;

#[derive(Debug)]
struct Tracer {
    sink: TraceSink,
    init: Instant,
    state: Mutex<State>,
}

static TRACER: OnceLock<Tracer> = OnceLock::new();

/// Starts tracing. Call first thing in `main`; a second call is ignored.
/// Tracing costs under 0.1 ms in total (ADR 0117): a mark is one mutex
/// push of a few bytes.
///
/// Guarantee: neither `init` nor any other function of this module starts
/// a thread (the GTK shell sets environment variables after `init`, which
/// is sound only while the process has one thread; ADR 0109 start-up rule
/// 1). `init` reads two clocks and stores the tracer; `finish` writes on
/// the calling thread. Checked by `tests/trace_init.rs`.
pub fn init(sink: TraceSink) {
    let init = Instant::now();
    let anchor = platform_anchor();
    let _ = TRACER.set(Tracer {
        sink,
        init,
        state: Mutex::new(State {
            anchor,
            marks: Vec::with_capacity(24),
            ..State::default()
        }),
    });
}

/// Whether [`init`] was called.
pub fn enabled() -> bool {
    TRACER.get().is_some()
}

fn with_state(f: impl FnOnce(&mut State)) {
    if let Some(t) = TRACER.get() {
        let mut st = t.state.lock().unwrap_or_else(|p| p.into_inner());
        f(&mut st);
    }
}

/// Records `mark` (unless `once` and a mark of that name exists): kept for
/// [`finish`] before it ran; appended to the sink at once after it.
fn record(mark: Mark, once: bool) {
    let Some(t) = TRACER.get() else { return };
    let mut st = t.state.lock().unwrap_or_else(|p| p.into_inner());
    if once && st.marks.iter().any(|m| m.name == mark.name) {
        return;
    }
    if !st.finished {
        st.marks.push(mark);
        return;
    }
    if st.late >= MAX_LATE_MARKS {
        return;
    }
    st.late += 1;
    let mut line = String::with_capacity(96);
    render_mark(&mut line, &mark, st.anchor, t.init);
    st.marks.push(mark);
    // Written under the lock, after `finish` wrote the file under it too:
    // a late mark recorded while `finish` was writing (the plugin host's
    // `plugin_index_loaded` racing the first content) used to append to a
    // file not created yet, or be truncated away by it.
    write_sink(&t.sink, line.as_bytes(), true);
    drop(st);
}

/// Writes `text` to the sink: the first write creates (or truncates) a
/// file, later ones (`append`) add to it.
fn write_sink(sink: &TraceSink, text: &[u8], append: bool) {
    match sink {
        TraceSink::Stderr => {
            let _ = std::io::stderr().write_all(text);
        }
        TraceSink::File(path) if append => {
            if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(path) {
                let _ = f.write_all(text);
            }
        }
        TraceSink::File(path) => {
            let _ = std::fs::write(path, text);
        }
    }
}

/// Set when the first `first_frame_presented` mark is recorded, whether or
/// not tracing is enabled.
static FIRST_FRAME: AtomicBool = AtomicBool::new(false);

/// The mark the shells record when a window presented its first frame.
pub const FIRST_FRAME_MARK: &str = "first_frame_presented";

fn note(name: &str) {
    if name == FIRST_FRAME_MARK {
        FIRST_FRAME.store(true, Ordering::Release);
    }
}

/// Whether a window of this process has presented its first frame (a
/// `first_frame_presented` mark was recorded through [`mark`],
/// [`mark_instant`] or [`mark_at`]). Work that must never run before the
/// first frame checks this (the plugin host: `docs/specs/plugins.md` 4.1).
pub fn first_frame_presented() -> bool {
    FIRST_FRAME.load(Ordering::Acquire)
}

/// Records a mark now, from any thread. No-op when tracing is off.
pub fn mark(name: &'static str) {
    mark_instant(name, Instant::now(), &[]);
}

/// Records a mark now with extra fields.
pub fn mark_with(name: &'static str, fields: &[Field]) {
    mark_instant(name, Instant::now(), fields);
}

/// Records a mark taken earlier (for example `main` before the command
/// line was parsed).
pub fn mark_instant(name: &'static str, at: Instant, fields: &[Field]) {
    note(name);
    record(
        Mark {
            name,
            when: When::At(at),
            fields: fields.to_vec(),
        },
        false,
    );
}

/// Records a mark once: later calls with the same name are ignored.
pub fn mark_once(name: &'static str) {
    record(
        Mark {
            name,
            when: When::At(Instant::now()),
            fields: Vec::new(),
        },
        true,
    );
}

/// Records a mark with a timestamp taken elsewhere (presentation feedback:
/// `GdkFrameTimings` presentation time, DXGI frame statistics), in ns on
/// the trace clock, with the source named (`wp_presentation`, `dxgi`,
/// `swap` when no feedback exists).
pub fn mark_at(name: &'static str, t_ns: u64, source: &'static str) {
    note(name);
    record(
        Mark {
            name,
            when: When::Ns(t_ns),
            fields: vec![Field::Str("source", source)],
        },
        false,
    );
}

/// Supplies the clock anchor: `ns` is the trace clock (QPC in ns on
/// Windows) read immediately next to `at`. Linux needs no call.
pub fn set_clock_anchor(at: Instant, ns: u64) {
    with_state(|st| st.anchor = Some((at, ns)));
}

/// Adds a header field the core cannot know (`session`, `compositor`,
/// `gpu_renderer`, `scale`, `refresh_mhz`). `value` is written as a JSON
/// string.
pub fn set_info(key: &'static str, value: impl Into<String>) {
    let value = value.into();
    with_state(|st| {
        st.info.retain(|(k, _)| *k != key);
        st.info.push((key, value));
    });
}

/// Writes the header, the marks and the summary. Called after
/// `first_content_presented`, or at exit. Only the first call writes;
/// marks recorded afterwards are appended one line each (module docs).
pub fn finish() {
    let Some(t) = TRACER.get() else { return };
    let mut st = t.state.lock().unwrap_or_else(|p| p.into_inner());
    if st.finished {
        return;
    }
    st.finished = true;
    let t0 = t0_from_env().map(|ns| (ns, "env")).or_else(process_start);
    let text = render(&st, t.init, t0, &os_name(), power_profile().as_deref());
    // Under the lock: no late mark is appended before this file exists.
    write_sink(&t.sink, text.as_bytes(), false);
    drop(st);
}

/// Parses the harness's t0 (decimal ns).
fn t0_from_env() -> Option<u64> {
    parse_t0(&std::env::var(t0_env_var()).ok()?)
}

fn parse_t0(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.is_empty() || s.len() > 20 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// Converts a mark time to ns on the trace clock.
fn to_ns(when: When, anchor: Option<(Instant, u64)>, init: Instant) -> u64 {
    match when {
        When::Ns(ns) => ns,
        When::At(at) => {
            let (base_at, base_ns) = anchor.unwrap_or((init, 0));
            if at >= base_at {
                base_ns.saturating_add(nanos(at - base_at))
            } else {
                base_ns.saturating_sub(nanos(base_at - at))
            }
        }
    }
}

fn nanos(d: std::time::Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

fn json_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c == '\u{7f}' => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// The whole trace text. `t0` is `(ns, source)`.
fn render(
    st: &State,
    init: Instant,
    t0: Option<(u64, &'static str)>,
    os: &str,
    power: Option<&str>,
) -> String {
    let anchored = st.anchor.is_some();
    // Without an anchor the marks are relative to `init`, so an absolute t0
    // cannot be compared with them.
    let (t0_ns, t0_source) = match t0 {
        Some((ns, src)) if anchored => (ns, src),
        _ => (0, "init"),
    };
    let mut out = String::with_capacity(256 + 96 * st.marks.len());
    out.push_str(r#"{"v":1,"kind":"header","app_version":"#);
    json_str(&mut out, env!("CARGO_PKG_VERSION"));
    out.push_str(r#","profile":"#);
    json_str(
        &mut out,
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        },
    );
    out.push_str(r#","os":"#);
    json_str(&mut out, os);
    if let Some(p) = power {
        out.push_str(r#","power_profile":"#);
        json_str(&mut out, p);
    }
    for (k, v) in &st.info {
        out.push(',');
        json_str(&mut out, k);
        out.push(':');
        json_str(&mut out, v);
    }
    out.push_str(r#","t0_source":"#);
    json_str(&mut out, t0_source);
    let _ = writeln!(out, r#","t0_ns":{t0_ns}}}"#);
    let mut cold = None;
    for m in &st.marks {
        let ns = to_ns(m.when, st.anchor, init);
        if m.name == "first_content_presented" && cold.is_none() {
            cold = Some(ns.saturating_sub(t0_ns));
        }
        render_mark(&mut out, m, st.anchor, init);
    }
    out.push_str(r#"{"v":1,"kind":"summary","cold_start_ns":"#);
    match cold {
        Some(ns) => {
            let _ = write!(out, "{ns}");
        }
        None => out.push_str("null"),
    }
    out.push_str(r#","metric":"first_content_presented - t0"}"#);
    out.push('\n');
    out
}

/// One `mark` line.
fn render_mark(out: &mut String, m: &Mark, anchor: Option<(Instant, u64)>, init: Instant) {
    let ns = to_ns(m.when, anchor, init);
    out.push_str(r#"{"v":1,"kind":"mark","name":"#);
    json_str(out, m.name);
    let _ = write!(out, r#","t_ns":{ns}"#);
    for f in &m.fields {
        out.push(',');
        match *f {
            Field::Bool(k, v) => {
                json_str(out, k);
                let _ = write!(out, ":{v}");
            }
            Field::Int(k, v) => {
                json_str(out, k);
                let _ = write!(out, ":{v}");
            }
            Field::Str(k, v) => {
                json_str(out, k);
                out.push(':');
                json_str(out, v);
            }
        }
    }
    out.push_str("}\n");
}

fn os_name() -> String {
    #[cfg(target_os = "linux")]
    {
        // `/proc/sys/kernel/osrelease` is one short line.
        let release = std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .ok()
            .map(|s| s.trim().chars().take(64).collect::<String>());
        match release {
            Some(r) if !r.is_empty() => format!("linux {r}"),
            _ => "linux".into(),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        std::env::consts::OS.into()
    }
}

/// ACPI platform profile (`power-saver`, `balanced`, `performance`, or the
/// firmware's names), read at write time only.
fn power_profile() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let s = std::fs::read_to_string("/sys/firmware/acpi/platform_profile").ok()?;
        let s: String = s.trim().chars().take(32).collect();
        (!s.is_empty()).then_some(s)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[cfg(target_os = "linux")]
fn platform_anchor() -> Option<(Instant, u64)> {
    use rustix::time::{ClockId, clock_gettime};
    let at = Instant::now();
    let ts = clock_gettime(ClockId::Monotonic);
    Some((at, timespec_ns(ts.tv_sec, ts.tv_nsec)))
}

#[cfg(not(target_os = "linux"))]
fn platform_anchor() -> Option<(Instant, u64)> {
    None
}

#[cfg(target_os = "linux")]
fn timespec_ns(sec: i64, nsec: i64) -> u64 {
    u64::try_from(sec)
        .unwrap_or(0)
        .saturating_mul(1_000_000_000)
        .saturating_add(u64::try_from(nsec).unwrap_or(0))
}

/// Process start on `CLOCK_MONOTONIC`: field 22 of `/proc/self/stat` is the
/// start time in clock ticks after boot on the boot-time clock, which also
/// counts suspend; the difference between the boot-time and monotonic
/// clocks now converts it.
#[cfg(target_os = "linux")]
fn process_start() -> Option<(u64, &'static str)> {
    use rustix::time::{ClockId, clock_gettime};
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    let ticks = parse_starttime(&stat)?;
    let hz = rustix::param::clock_ticks_per_second().max(1);
    let start_boot = ticks.saturating_mul(1_000_000_000) / hz;
    let boot = clock_gettime(ClockId::Boottime);
    let mono = clock_gettime(ClockId::Monotonic);
    let offset = timespec_ns(boot.tv_sec, boot.tv_nsec)
        .saturating_sub(timespec_ns(mono.tv_sec, mono.tv_nsec));
    Some((start_boot.saturating_sub(offset), "proc"))
}

#[cfg(not(target_os = "linux"))]
fn process_start() -> Option<(u64, &'static str)> {
    None
}

/// Field 22 of a `/proc/<pid>/stat` line. The command name (field 2) is in
/// parentheses and may contain spaces and parentheses, so fields are
/// counted after the last `)`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_starttime(stat: &str) -> Option<u64> {
    let rest = &stat[stat.rfind(')')? + 1..];
    // After `)`: field 3 (state) is the first.
    rest.split_ascii_whitespace().nth(22 - 3)?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn lines(s: &str) -> Vec<&str> {
        s.lines().collect()
    }

    #[test]
    fn format_header_marks_summary() {
        let init = Instant::now();
        let st = State {
            marks: vec![
                Mark {
                    name: "main",
                    when: When::At(init + Duration::from_micros(5)),
                    fields: vec![],
                },
                Mark {
                    name: "config_loaded",
                    when: When::At(init + Duration::from_micros(40)),
                    fields: vec![Field::Bool("cached", true)],
                },
                Mark {
                    name: "first_content_presented",
                    when: When::Ns(1_000_120_000),
                    fields: vec![Field::Str("source", "wp_presentation")],
                },
            ],
            info: vec![("session", "wayland \"x\"".into())],
            anchor: Some((init, 1_000_000_000)),
            finished: false,
            late: 0,
        };
        let text = render(
            &st,
            init,
            Some((999_000_000, "env")),
            "linux 7.3",
            Some("power-saver"),
        );
        let l = lines(&text);
        assert_eq!(l.len(), 5);
        assert!(l[0].starts_with(r#"{"v":1,"kind":"header","app_version":""#));
        assert!(l[0].contains(r#""os":"linux 7.3","power_profile":"power-saver""#));
        assert!(l[0].contains(r#""session":"wayland \"x\"""#));
        assert!(l[0].ends_with(r#""t0_source":"env","t0_ns":999000000}"#));
        assert_eq!(
            l[1],
            r#"{"v":1,"kind":"mark","name":"main","t_ns":1000005000}"#
        );
        assert_eq!(
            l[2],
            r#"{"v":1,"kind":"mark","name":"config_loaded","t_ns":1000040000,"cached":true}"#
        );
        assert_eq!(
            l[3],
            r#"{"v":1,"kind":"mark","name":"first_content_presented","t_ns":1000120000,"source":"wp_presentation"}"#
        );
        assert_eq!(
            l[4],
            r#"{"v":1,"kind":"summary","cold_start_ns":1120000,"metric":"first_content_presented - t0"}"#
        );
    }

    #[test]
    fn without_anchor_times_are_relative_to_init() {
        let init = Instant::now();
        let st = State {
            marks: vec![Mark {
                name: "main",
                when: When::At(init + Duration::from_nanos(7)),
                fields: vec![Field::Int("frame", -1)],
            }],
            ..State::default()
        };
        let text = render(&st, init, Some((5, "env")), "windows", None);
        let l = lines(&text);
        assert!(l[0].ends_with(r#""t0_source":"init","t0_ns":0}"#));
        assert_eq!(
            l[1],
            r#"{"v":1,"kind":"mark","name":"main","t_ns":7,"frame":-1}"#
        );
        assert!(l[2].contains(r#""cold_start_ns":null"#));
    }

    #[test]
    fn t0_parsing_is_strict() {
        assert_eq!(parse_t0("6377155301000"), Some(6_377_155_301_000));
        assert_eq!(parse_t0(" 12\n"), Some(12));
        for bad in ["", "-1", "1e9", "0x10", "99999999999999999999999", "12 34"] {
            assert_eq!(parse_t0(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn json_strings_are_escaped() {
        let mut s = String::new();
        json_str(&mut s, "a\"b\\c\n\u{1}\u{7f}é");
        assert_eq!(s, r#""a\"b\\c\n\u0001\u007fé""#);
    }

    #[test]
    fn proc_stat_starttime() {
        // Field 22 is the start time; the command name has spaces and `)`.
        let line =
            "1234 (we ird) name) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 424242 20 21";
        assert_eq!(parse_starttime(line), Some(424_242));
        assert_eq!(parse_starttime("garbage"), None);
        assert_eq!(parse_starttime("1 (x) S 1 2"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn process_start_is_before_now() {
        let (start, src) = process_start().expect("readable /proc/self/stat");
        assert_eq!(src, "proc");
        let (_, now) = platform_anchor().unwrap();
        assert!(start <= now, "{start} > {now}");
        // This test process started less than an hour ago.
        assert!(now - start < 3_600_000_000_000);
    }
}
