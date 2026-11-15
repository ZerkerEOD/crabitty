//! In-process throughput and memory benchmark for the VT engine (ADR 0117,
//! spec section 13 item 6). Standard library only; no benchmark framework.
//!
//! Measures, as the median of N runs (each run feeds every metric once, so
//! drift affects all metrics alike):
//! - `parser/<stream>`: `Parser` alone with a counting `Perform`;
//! - `terminal-80x24/<stream>` and `terminal-200x60/<stream>`: the full
//!   `Terminal` (parser, executor, grid);
//!
//! for the `ascii` and `mixed` streams of `examples/common/streams.rs`
//! (at least 256 MiB each by default, fed in 64 KiB chunks as a PTY reader
//! would), and `memory_bytes` for an idle 80x24 terminal and for 10 000
//! lines of 80 columns of scrollback.
//!
//! MB/s is 10^6 bytes delivered per second, as in report 17. Line ends are
//! CRLF by default: that is what a terminal receives from a default-termios
//! PTY (`onlcr`); `--lf` feeds the bare-LF stream instead.
//!
//! Output: human-readable lines, then one JSON line (starting with
//! `{"bench":`) for `scripts/bench-gate.sh`.
//!
//! Usage (from `crates/vt-core`):
//! `cargo run --release --example throughput -- [--runs N] [--mib M]
//! [--chunk BYTES] [--lf] [--only parser|terminal|memory] [--stream ascii|mixed]`

#[path = "common/streams.rs"]
#[allow(dead_code)]
mod streams;

use std::hint::black_box;
use std::time::Instant;

use hermitty_vt_core::config::{C1Policy, Limits};
use hermitty_vt_core::parser::{Csi, Dcs, Osc, Parser, Perform, StringKind};
use hermitty_vt_core::{Config, Size, Terminal};

use streams::Kind;

/// Counts actions; cheap enough that the parser dominates.
#[derive(Default)]
struct Counter {
    printed: u64,
    actions: u64,
}

impl Perform for Counter {
    fn print(&mut self, c: char) {
        self.printed += u64::from(u32::from(c) != 0);
    }
    fn print_ascii(&mut self, bytes: &[u8]) {
        self.printed += bytes.len() as u64;
    }
    fn execute(&mut self, _control: u8) {
        self.actions += 1;
    }
    fn csi_dispatch(&mut self, csi: &Csi<'_>) {
        self.actions += 1 + csi.params.len() as u64;
    }
    fn esc_dispatch(&mut self, _intermediates: &[u8], _final_byte: u8) {
        self.actions += 1;
    }
    fn osc_dispatch(&mut self, _osc: &Osc<'_>) {
        self.actions += 1;
    }
    fn dcs_hook(&mut self, _dcs: &Dcs<'_>) {
        self.actions += 1;
    }
    fn string_dispatch(&mut self, _kind: StringKind, _payload: &[u8]) {
        self.actions += 1;
    }
}

#[derive(Clone, Debug)]
struct Options {
    runs: usize,
    mib: usize,
    chunk: usize,
    lf: bool,
    only: Option<String>,
    stream: Option<String>,
}

fn options() -> Options {
    let mut o = Options {
        runs: 5,
        mib: 256,
        chunk: 64 << 10,
        lf: false,
        only: None,
        stream: None,
    };
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut value = |name: &str| -> usize {
            args.next()
                .and_then(|v| v.parse().ok())
                .unwrap_or_else(|| usage(&format!("{name} needs a number")))
        };
        match a.as_str() {
            "--runs" => o.runs = value("--runs").max(1),
            "--mib" => o.mib = value("--mib").max(1),
            "--chunk" => o.chunk = value("--chunk").max(1),
            "--lf" => o.lf = true,
            "--only" => o.only = args.next(),
            "--stream" => o.stream = args.next(),
            "-h" | "--help" => usage(""),
            other => usage(&format!("unknown argument {other}")),
        }
    }
    o
}

fn usage(msg: &str) -> ! {
    if !msg.is_empty() {
        eprintln!("{msg}");
    }
    eprintln!(
        "usage: throughput [--runs N] [--mib M] [--chunk BYTES] [--lf] [--only parser|terminal|memory] [--stream ascii|mixed]"
    );
    std::process::exit(2);
}

fn crlf(block: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(block.len() + block.len() / 32);
    for &b in block {
        if b == b'\n' {
            v.push(b'\r');
        }
        v.push(b);
    }
    v
}

struct Stream {
    kind: Kind,
    block: Vec<u8>,
    repeats: usize,
}

impl Stream {
    fn bytes(&self) -> u64 {
        (self.block.len() * self.repeats) as u64
    }

    /// Calls `f` on every chunk of the full stream.
    fn feed(&self, chunk: usize, mut f: impl FnMut(&[u8])) {
        for _ in 0..self.repeats {
            for c in self.block.chunks(chunk) {
                f(c);
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Subject {
    Parser,
    Terminal(u16, u16),
}

impl Subject {
    fn name(self) -> String {
        match self {
            Subject::Parser => "parser".to_string(),
            Subject::Terminal(c, r) => format!("terminal-{c}x{r}"),
        }
    }
}

/// One timed pass. Returns seconds and whether the engine did visible work.
fn pass(subject: Subject, stream: &Stream, chunk: usize) -> (f64, bool) {
    match subject {
        Subject::Parser => {
            let mut p = Parser::new(&Limits::default(), C1Policy::Ignore);
            let mut c = Counter::default();
            let start = Instant::now();
            stream.feed(chunk, |b| p.advance(&mut c, b));
            let secs = start.elapsed().as_secs_f64();
            black_box((c.printed, c.actions));
            (secs, c.printed > 0)
        }
        Subject::Terminal(cols, rows) => {
            let mut t = Terminal::new(Config {
                size: Size::new(cols, rows),
                ..Config::default()
            });
            let mut replies = Vec::new();
            let start = Instant::now();
            stream.feed(chunk, |b| {
                t.advance(b);
                t.take_replies(&mut replies);
                replies.clear();
                let _ = t.drain_events().count();
            });
            let secs = start.elapsed().as_secs_f64();
            black_box(t.digest());
            (secs, grid_has_content(&t))
        }
    }
}

fn grid_has_content(t: &Terminal) -> bool {
    let g = t.primary_grid();
    g.history_len() > 0
        || (0..g.size().rows).any(|r| {
            g.active_row(r)
                .is_some_and(|row| row.row().cells().iter().any(|c| !c.is_empty()))
        })
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(f64::total_cmp);
    let n = v.len();
    if n == 0 {
        return 0.0;
    }
    if n % 2 == 1 {
        v[n / 2]
    } else {
        f64::midpoint(v[n / 2 - 1], v[n / 2])
    }
}

struct Metric {
    name: String,
    samples: Vec<f64>,
    stub: bool,
}

struct Memory {
    idle_80x24: u64,
    idle_alternate_allocated: bool,
    scrollback_10000x80: u64,
    scrollback_rows: usize,
}

fn memory() -> Memory {
    let idle = Terminal::new(Config::default());
    let idle_bytes =
        idle.primary_grid().memory_bytes() + idle.alternate_grid().map_or(0, |g| g.memory_bytes());

    let mut config = Config::default();
    config.limits.scrollback_rows = 10_000;
    let mut t = Terminal::new(config);
    let line = [b'x'; 80];
    for _ in 0..(10_000 + 24) {
        t.advance(&line);
        t.advance(b"\r\n");
    }
    let g = t.primary_grid();
    Memory {
        idle_80x24: idle_bytes,
        idle_alternate_allocated: idle.alternate_grid().is_some(),
        scrollback_10000x80: g.memory_bytes(),
        scrollback_rows: g.history_len(),
    }
}

fn json_str(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

fn main() {
    let o = options();
    let want = |k: &str| o.only.as_deref().is_none_or(|x| x == k);
    let target = o.mib << 20;

    let streams: Vec<Stream> = [Kind::Ascii, Kind::Mixed]
        .into_iter()
        .filter(|k| o.stream.as_deref().is_none_or(|x| x == k.name()))
        .map(|kind| {
            let base = streams::block(kind);
            let block = if o.lf { base } else { crlf(&base) };
            let repeats = streams::repeats(block.len(), target);
            Stream {
                kind,
                block,
                repeats,
            }
        })
        .collect();

    let mut subjects = Vec::new();
    if want("parser") {
        subjects.push(Subject::Parser);
    }
    if want("terminal") {
        subjects.push(Subject::Terminal(80, 24));
        subjects.push(Subject::Terminal(200, 60));
    }

    let mut metrics: Vec<(Subject, usize, Metric)> = Vec::new();
    for &s in &subjects {
        for (i, st) in streams.iter().enumerate() {
            metrics.push((
                s,
                i,
                Metric {
                    name: format!("{}/{}", s.name(), st.kind.name()),
                    samples: Vec::new(),
                    stub: false,
                },
            ));
        }
    }

    println!(
        "vt-core throughput: {} run(s), chunk {} B, line ends {}",
        o.runs,
        o.chunk,
        if o.lf { "LF" } else { "CRLF" }
    );
    for st in &streams {
        println!(
            "  stream {}: {} bytes ({} x {}-byte block, fnv1a {:016x})",
            st.kind.name(),
            st.bytes(),
            st.repeats,
            st.block.len(),
            streams::fingerprint(&st.block)
        );
    }

    // Warm-up: one block per metric, untimed.
    for (s, i, _) in &metrics {
        let st = &streams[*i];
        let one = Stream {
            kind: st.kind,
            block: st.block.clone(),
            repeats: 1,
        };
        let _ = pass(*s, &one, o.chunk);
    }

    for _ in 0..o.runs {
        for (s, i, m) in &mut metrics {
            let st = &streams[*i];
            let (secs, worked) = pass(*s, st, o.chunk);
            m.samples.push(st.bytes() as f64 / 1e6 / secs.max(1e-9));
            m.stub |= !worked;
        }
    }

    let mem = want("memory").then(memory);

    let mut any_stub = false;
    let mut rows = Vec::new();
    for (_, _, m) in &mut metrics {
        let mut v = m.samples.clone();
        let med = median(&mut v);
        let (lo, hi) = (
            v.first().copied().unwrap_or(0.0),
            v.last().copied().unwrap_or(0.0),
        );
        any_stub |= m.stub;
        println!(
            "  {:<24} {:>10.1} MB/s median  (min {:.1}, max {:.1}){}",
            m.name,
            med,
            lo,
            hi,
            if m.stub {
                "  [stub: no visible work]"
            } else {
                ""
            }
        );
        let samples: Vec<String> = m.samples.iter().map(|x| format!("{x:.3}")).collect();
        rows.push(format!(
            "{{\"name\":{},\"unit\":\"MB/s\",\"better\":\"higher\",\"median\":{med:.3},\"min\":{lo:.3},\"max\":{hi:.3},\"samples\":[{}],\"stub\":{}}}",
            json_str(&m.name),
            samples.join(","),
            m.stub
        ));
    }
    if let Some(m) = &mem {
        let idle_stub = m.idle_80x24 == 0;
        let sb_stub = m.scrollback_rows < 10_000;
        any_stub |= idle_stub || sb_stub;
        println!(
            "  {:<24} {:>10} bytes (spec 13 budget: 65536 including parser buffers, which this does not count){}",
            "memory/idle-80x24",
            m.idle_80x24,
            if m.idle_alternate_allocated {
                "  [alternate grid allocated at idle]"
            } else {
                ""
            }
        );
        println!(
            "  {:<24} {:>10} bytes for {} history rows (spec 13 budget: 8000000){}",
            "memory/scrollback-10000x80",
            m.scrollback_10000x80,
            m.scrollback_rows,
            if sb_stub {
                "  [stub: scrollback not populated]"
            } else {
                ""
            }
        );
        for (name, v, stub) in [
            ("memory/idle-80x24", m.idle_80x24, idle_stub),
            ("memory/scrollback-10000x80", m.scrollback_10000x80, sb_stub),
        ] {
            rows.push(format!(
                "{{\"name\":{},\"unit\":\"bytes\",\"better\":\"lower\",\"median\":{v},\"min\":{v},\"max\":{v},\"samples\":[{v}],\"stub\":{stub}}}",
                json_str(name)
            ));
        }
    }
    if any_stub {
        println!(
            "  WARNING: stub behaviour detected (marked above). These numbers measure the \
             interface skeleton, not an engine; re-run when the parser, executor and grid land."
        );
    }
    println!(
        "{{\"bench\":\"vt-core-throughput\",\"version\":1,\"runs\":{},\"chunk\":{},\"line_end\":\"{}\",\"stub\":{},\"metrics\":[{}]}}",
        o.runs,
        o.chunk,
        if o.lf { "lf" } else { "crlf" },
        any_stub,
        rows.join(",")
    );
}
