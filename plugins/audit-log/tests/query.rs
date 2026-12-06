//! The query engine over real chains in a temporary data folder: search
//! across chains, filters, running commands, timelines with their own
//! rows, output pages and output search through a fake store, an index
//! that lies, and redaction.

mod common;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{T0, signer, temp_dir};

use crabitty_plugin_audit_log::clock::ManualClock;
use crabitty_plugin_audit_log::index;
use crabitty_plugin_audit_log::log::{AuditLog, LogConfig};
use crabitty_plugin_audit_log::query::{
    At, Engine, ExitFilter, Filter, NoOutput, OutErr, OutEvent, OutLoc, OutPage, OutputSource,
    RowKind,
};
use crabitty_plugin_audit_log::record::{self, body, body2};
use crabitty_plugin_audit_log::store::DirStore;

const RUN: &str = "00000000000000aa";
const RUN2: &str = "00000000000000bb";

/// A chain writer in a data folder.
struct W {
    log: AuditLog,
    clock: ManualClock,
    run: String,
}

impl W {
    fn new(data: &Path, chain: &str, t: u64, run: &str) -> Self {
        let clock = ManualClock::new(t);
        let st = DirStore::new(data.join(chain)).unwrap();
        let (log, _) = AuditLog::open(
            Box::new(st),
            Box::new(clock.clone()),
            LogConfig {
                version: record::V2,
                ..LogConfig::default()
            },
            Some(signer()),
        )
        .unwrap();
        let mut w = Self {
            log,
            clock,
            run: run.to_owned(),
        };
        w.session("start");
        w
    }

    fn session(&mut self, event: &str) {
        let who = body2::Identity {
            run: self.run.clone(),
            host_kind: "daemon".into(),
            instance: "primary".into(),
            machine: Some("box".into()),
            ..Default::default()
        };
        self.log
            .append(&body2::session(event, "1", "0", true, &who))
            .unwrap();
    }

    fn at(&self) -> u64 {
        self.clock_now()
    }

    fn clock_now(&self) -> u64 {
        use crabitty_plugin_audit_log::clock::Clock;
        self.clock.now_ms()
    }

    fn begin(&self, pane: u64, cmd: u64, line: &str) -> body2::Begin {
        body2::Begin {
            run: self.run.clone(),
            pane,
            tab: 1,
            window: 1,
            cmd,
            session_name: Some("work".into()),
            window_title: Some("main window".into()),
            tab_title: Some("build".into()),
            command: Some(line.into()),
            cwd: Some("/srv/app".into()),
            host: Some("prox1".into()),
            user: Some("alice".into()),
            started: self.at(),
            ..Default::default()
        }
    }

    /// A finished command (begin and end), `ms` long.
    fn cmd(&mut self, pane: u64, cmd: u64, line: &str, exit: i64, elevated: Option<&str>) {
        self.cmd_out(pane, cmd, line, exit, elevated, None);
    }

    fn cmd_out(
        &mut self,
        pane: u64,
        cmd: u64,
        line: &str,
        exit: i64,
        elevated: Option<&str>,
        frame: Option<&str>,
    ) {
        self.clock.advance(10);
        let b = self.begin(pane, cmd, line);
        self.log.append(&body2::begin(&b)).unwrap();
        self.clock.advance(5);
        let e = body2::End {
            state: "finished".into(),
            exit: Some(exit),
            finished: self.at(),
            duration_ms: Some(5),
            elevated: elevated.map(str::to_owned),
            ..Default::default()
        };
        let mut o = body2::OutRef::off();
        if let Some(f) = frame {
            o.state = "stored".into();
            o.frame = Some(f.to_owned());
            o.file = Some("out-0000000000-20261116.bin".into());
            o.offset = Some(32);
            o.stored = Some(10);
            o.hash = Some("0".repeat(64));
        }
        self.log.append(&body2::command(&b, &e, &o)).unwrap();
        let _ = self.log.end_batch();
    }

    fn running(&mut self, pane: u64, cmd: u64, line: &str) -> body2::Begin {
        self.clock.advance(10);
        let b = self.begin(pane, cmd, line);
        self.log.append(&body2::begin(&b)).unwrap();
        let _ = self.log.end_batch();
        b
    }

    /// The end of a command that [`W::running`] began.
    fn ends(&mut self, b: &body2::Begin, exit: i64) {
        self.clock.advance(5);
        let e = body2::End {
            state: "finished".into(),
            exit: Some(exit),
            finished: self.at(),
            duration_ms: Some(5),
            ..Default::default()
        };
        self.log
            .append(&body2::command(b, &e, &body2::OutRef::off()))
            .unwrap();
        let _ = self.log.end_batch();
    }
}

fn engine(data: &Path) -> Engine {
    Engine::new(data, Arc::new(NoOutput))
}

fn words(q: &str) -> Filter {
    Filter::text(q)
}

#[test]
fn search_merges_chains_by_time() {
    let data = temp_dir("q-merge");
    let mut a = W::new(&data, "log2", T0, RUN);
    let mut b = W::new(&data, "log2@00000000000000bb", T0 + 3, RUN2);
    for i in 0..20u64 {
        a.cmd(1, i + 1, &format!("make a{i}"), 0, None);
        b.cmd(2, i + 1, &format!("make b{i}"), 0, None);
    }
    let mut e = engine(&data);
    let h = e.search(&Filter::default(), None, 500).unwrap();
    assert!(h.done && h.next.is_none());
    assert_eq!(h.rows.len(), 40);
    let ends: Vec<u64> = h.rows.iter().map(|r| r.ended.unwrap()).collect();
    let mut sorted = ends.clone();
    sorted.sort_unstable_by(|x, y| y.cmp(x));
    assert_eq!(ends, sorted, "newest first across chains");
    assert!(h.rows.iter().any(|r| r.id.starts_with("local|log2@")));
    assert!(h.rows.iter().any(|r| r.id.starts_with("local|log2|")));
    // Pages of 7 give the same rows in the same order.
    let mut paged = Vec::new();
    let mut cur = None;
    loop {
        let p = e.search(&Filter::default(), cur.as_deref(), 7).unwrap();
        paged.extend(p.rows.iter().map(|r| r.id.clone()));
        match p.next {
            Some(n) => cur = Some(n),
            None => break,
        }
    }
    let all: Vec<String> = h.rows.iter().map(|r| r.id.clone()).collect();
    assert_eq!(paged, all);
}

#[test]
fn filters_combine() {
    let data = temp_dir("q-filters");
    let mut w = W::new(&data, "log2", T0, RUN);
    w.cmd(1, 1, "cargo build --release", 0, None);
    w.cmd(1, 2, "cargo test", 101, None);
    w.cmd(2, 3, "sudo systemctl restart nginx", 0, Some("root"));
    w.cmd(2, 4, "ls /srv", 0, None);
    let mut e = engine(&data);
    let n = |e: &mut Engine, f: &Filter| e.search(f, None, 100).unwrap().rows.len();
    assert_eq!(n(&mut e, &words("cargo")), 2);
    assert_eq!(n(&mut e, &words("CARGO test")), 1);
    // Words may match different fields: the command and the folder.
    assert_eq!(n(&mut e, &words("ls app")), 1);
    let failed = Filter {
        exit: ExitFilter::Failed,
        ..words("cargo")
    };
    assert_eq!(n(&mut e, &failed), 1);
    let code = Filter {
        exit: ExitFilter::Code(101),
        ..Filter::default()
    };
    assert_eq!(n(&mut e, &code), 1);
    let host = Filter {
        host: Some("PROX".into()),
        tab: Some("buil".into()),
        ..words("nginx")
    };
    assert_eq!(n(&mut e, &host), 1);
    let other_host = Filter {
        host: Some("db1".into()),
        ..Filter::default()
    };
    assert_eq!(n(&mut e, &other_host), 0);
    let pane = Filter {
        pane: Some((RUN.into(), 2)),
        ..Filter::default()
    };
    assert_eq!(n(&mut e, &pane), 2);
    let elevated_ok = Filter {
        elevated: true,
        exit: ExitFilter::Ok,
        ..Filter::default()
    };
    assert_eq!(n(&mut e, &elevated_ok), 1);
    let window = Filter {
        window: Some("main".into()),
        session: Some("work".into()),
        user: Some("ali".into()),
        ..Filter::default()
    };
    assert_eq!(n(&mut e, &window), 4);
}

#[test]
fn running_filter_lists_a_begin_without_an_end() {
    let data = temp_dir("q-running");
    let mut w = W::new(&data, "log2", T0, RUN);
    w.running(1, 1, "sleep 100 (old run)");
    w.session("end");
    // A new run: the old begin is not running any more.
    w.run = RUN2.into();
    w.session("start");
    w.cmd(1, 1, "echo done", 0, None);
    w.running(1, 2, "tail -f /var/log/syslog");
    let mut e = engine(&data);
    let running = Filter {
        running: true,
        ..Filter::default()
    };
    let h = e.search(&running, None, 100).unwrap();
    assert_eq!(h.rows.len(), 1);
    assert_eq!(h.rows[0].kind, RowKind::Running);
    assert_eq!(
        h.rows[0].command.as_deref(),
        Some("tail -f /var/log/syslog")
    );
    // Everything: the finished one, the running one, and the old one whose
    // end the log lost.
    let all = e.search(&Filter::default(), None, 100).unwrap();
    assert_eq!(all.rows.len(), 3);
    let lost = all
        .rows
        .iter()
        .find(|r| r.command.as_deref() == Some("sleep 100 (old run)"))
        .unwrap();
    assert_eq!(lost.kind, RowKind::Command);
    assert_eq!(lost.state.as_deref(), Some("lost"));
    // The begin that ended is not listed again beside its command.
    assert_eq!(e.search(&words("echo"), None, 100).unwrap().rows.len(), 1);
}

/// A search hit of a running command names the record of its start. When
/// the command has ended by the time its timeline is asked (the person
/// selects the hit a moment later), the page is the one around its
/// finished record, not "This entry is not in the log."
#[test]
fn a_timeline_asked_at_a_running_command_that_ended_since_is_around_its_finished_record() {
    let data = temp_dir("q-timeline-ended");
    let mut w = W::new(&data, "log2", T0, RUN);
    w.cmd(7, 1, "step 1", 0, None);
    w.cmd(8, 1, "other 1", 0, None);
    let b = w.running(7, 2, "make all");
    let mut e = engine(&data);
    let h = e.search(&words("make"), None, 100).unwrap();
    assert_eq!(h.rows.len(), 1);
    assert_eq!(h.rows[0].kind, RowKind::Running);
    let id = h.rows[0].id.clone();
    let commands = |t: &crabitty_plugin_audit_log::query::Timeline| -> Vec<String> {
        t.rows.iter().filter_map(|r| r.command.clone()).collect()
    };
    let while_running = e.timeline(RUN, 7, &At::Row(id.clone()), 1, 1).unwrap();
    assert_eq!(commands(&while_running), vec!["step 1", "make all"]);

    w.ends(&b, 0);
    w.cmd(7, 3, "step 3", 0, None);
    let after = e.timeline(RUN, 7, &At::Row(id.clone()), 1, 1).unwrap();
    assert_eq!(commands(&after), vec!["step 1", "make all", "step 3"]);
    assert_eq!(after.rows[1].kind, RowKind::Command);
    assert_ne!(after.rows[1].id, id, "the finished record has its own id");
    // The start of another pane's command is not an entry of this pane.
    let other = w.running(8, 2, "tail -f log");
    let hits = e.search(&words("tail"), None, 100).unwrap();
    let hit = hits.rows[0].id.clone();
    w.ends(&other, 0);
    assert!(e.timeline(RUN, 7, &At::Row(hit), 1, 1).is_err());
}

#[test]
fn elevated_filter() {
    let data = temp_dir("q-elevated");
    let mut w = W::new(&data, "log2", T0, RUN);
    w.cmd(1, 1, "sudo apt upgrade", 0, Some("root"));
    w.cmd(1, 2, "sudo -n true", 1, Some("requested"));
    w.cmd(1, 3, "psql", 0, Some("user:postgres"));
    w.cmd(1, 4, "ls", 0, None);
    let mut e = engine(&data);
    let f = Filter {
        elevated: true,
        ..Filter::default()
    };
    let h = e.search(&f, None, 100).unwrap();
    let got: Vec<&str> = h
        .rows
        .iter()
        .map(|r| r.elevated.as_deref().unwrap())
        .collect();
    assert_eq!(got, vec!["user:postgres", "requested", "root"]);
}

#[test]
fn timeline_before_after_cursor_is_stable() {
    let data = temp_dir("q-timeline");
    let mut w = W::new(&data, "log2", T0, RUN);
    for i in 1..=30u64 {
        w.cmd(7, i, &format!("step {i}"), 0, None);
        w.cmd(8, i, &format!("other {i}"), 0, None);
    }
    let mut e = engine(&data);
    let newest = e.timeline(RUN, 7, &At::Newest, 9, 0).unwrap();
    // Session start is the pane's run's own row; the page is the last 10
    // commands, oldest first.
    assert_eq!(newest.rows.len(), 10);
    assert_eq!(newest.rows[9].command.as_deref(), Some("step 30"));
    assert_eq!(newest.rows[0].command.as_deref(), Some("step 21"));
    assert!(newest.next.is_none());
    let prev = newest.prev.clone().unwrap();
    let older = e.timeline(RUN, 7, &At::Row(prev.clone()), 9, 0).unwrap();
    assert_eq!(
        older.rows.last().unwrap().command.as_deref(),
        Some("step 20")
    );
    assert_eq!(older.rows[0].command.as_deref(), Some("step 11"));
    let around = e
        .timeline(RUN, 7, &At::Row(older.rows[5].id.clone()), 2, 2)
        .unwrap();
    let ids: Vec<String> = around.rows.iter().map(|r| r.id.clone()).collect();
    // The log grows (more commands in both panes): the same asks give the
    // same pages.
    for i in 31..=40u64 {
        w.cmd(8, i, &format!("other {i}"), 0, None);
    }
    w.cmd(7, 31, "step 31", 0, None);
    let again = e.timeline(RUN, 7, &At::Row(prev), 9, 0).unwrap();
    assert_eq!(again, older);
    let around2 = e
        .timeline(RUN, 7, &At::Row(older.rows[5].id.clone()), 2, 2)
        .unwrap();
    assert_eq!(
        around2
            .rows
            .iter()
            .map(|r| r.id.clone())
            .collect::<Vec<_>>(),
        ids
    );
    // A search cursor too: the second page is the same after growth.
    let p1 = e.search(&words("step"), None, 5).unwrap();
    let c = p1.next.clone().unwrap();
    let p2 = e.search(&words("step"), Some(&c), 5).unwrap();
    w.cmd(7, 32, "step 32", 0, None);
    assert_eq!(e.search(&words("step"), Some(&c), 5).unwrap(), p2);
    // Time anchors: the newest row at or before the time.
    let t = older.rows[3].at;
    let by_time = e.timeline(RUN, 7, &At::Time(t), 0, 0).unwrap();
    assert_eq!(by_time.rows[0].id, older.rows[3].id);
}

#[test]
fn timeline_shows_gaps_and_sessions() {
    let data = temp_dir("q-gaps");
    let mut w = W::new(&data, "log2", T0, RUN);
    w.cmd(3, 1, "first", 0, None);
    w.log
        .gap(
            crabitty_plugin_audit_log::describe::GapReason::EventsLost,
            Some(4),
            vec!["commands".into()],
            "",
        )
        .unwrap();
    w.cmd(3, 2, "second", 0, None);
    w.session("end");
    let mut e = engine(&data);
    let t = e.timeline(RUN, 3, &At::Newest, 20, 0).unwrap();
    let kinds: Vec<RowKind> = t.rows.iter().map(|r| r.kind).collect();
    assert_eq!(
        kinds,
        vec![
            RowKind::Session,
            RowKind::Command,
            RowKind::Gap,
            RowKind::Command,
            RowKind::Session
        ]
    );
    assert!(t.rows[2].text.as_deref().unwrap().contains('4'));
    // An unknown pane: an empty page.
    assert!(
        e.timeline(RUN, 99, &At::Newest, 5, 5)
            .unwrap()
            .rows
            .is_empty()
    );
}

/// A fake output store: events per frame id, paged by event index;
/// optionally slow.
#[derive(Default)]
struct FakeOut {
    frames: BTreeMap<String, Vec<OutEvent>>,
    delay: Duration,
    /// Most events a page (0: as the budget allows).
    per_page: usize,
    asked: Mutex<Vec<(String, u64)>>,
}

impl OutputSource for FakeOut {
    fn events(&self, out: &OutLoc, from: u64, budget: usize) -> Result<OutPage, OutErr> {
        if out.state != "stored" {
            return Err(OutErr::NoneStored(out.state.clone()));
        }
        let f = out.frame.clone().unwrap_or_default();
        self.asked.lock().unwrap().push((f.clone(), from));
        std::thread::sleep(self.delay);
        let ev = self.frames.get(&f).ok_or(OutErr::KeyMissing)?;
        let mut events = Vec::new();
        let mut used = 0;
        let mut i = from as usize;
        while i < ev.len() {
            let n = match &ev[i] {
                OutEvent::Data { bytes, .. } => bytes.len(),
                _ => 0,
            };
            if !events.is_empty()
                && (used + n > budget || (self.per_page > 0 && events.len() >= self.per_page))
            {
                break;
            }
            used += n;
            events.push(ev[i].clone());
            i += 1;
        }
        Ok(OutPage {
            events,
            next: (i < ev.len()).then_some(i as u64),
            total: ev.len() as u64,
        })
    }
}

fn data_ev(s: &str) -> OutEvent {
    OutEvent::Data {
        ms: 1,
        bytes: s.as_bytes().to_vec(),
    }
}

#[test]
fn output_pages_resume_at_offset() {
    let data = temp_dir("q-output");
    let mut w = W::new(&data, "log2", T0, RUN);
    w.cmd_out(1, 1, "make", 0, None, Some("f1"));
    w.cmd(1, 2, "true", 0, None);
    let mut out = FakeOut::default();
    let events: Vec<OutEvent> = std::iter::once(OutEvent::Resize {
        cols: 120,
        rows: 30,
    })
    .chain((0..10).map(|i| data_ev(&format!("line {i}\r\n"))))
    .chain(std::iter::once(OutEvent::End { exit: Some(0) }))
    .collect();
    out.frames.insert("f1".into(), events.clone());
    let mut e = Engine::new(&data, Arc::new(out));
    let h = e.search(&words("make"), None, 10).unwrap();
    let id = h.rows[0].id.clone();
    let mut got = Vec::new();
    let mut from = 0;
    loop {
        let p = e.output(&id, from, 16).unwrap();
        assert!(p.events.len() <= 3, "small budget, small pages");
        got.extend(p.events);
        match p.next {
            Some(n) => from = n,
            None => break,
        }
    }
    assert_eq!(got, events);
    // Asked again from an offset: the same page.
    assert_eq!(e.output(&id, 4, 16).unwrap(), e.output(&id, 4, 16).unwrap());
    // A command with nothing stored says so in its own words.
    let none = e
        .search(&words("true"), None, 10)
        .unwrap()
        .rows
        .remove(0)
        .id;
    let err = e.output(&none, 0, 100).unwrap_err();
    assert!(err.sentence().contains("Not stored"), "{}", err.sentence());
    // The view's body: head, cut, tail, width.
    let body = crabitty_plugin_audit_log::query::body(&[
        OutEvent::Resize { cols: 90, rows: 20 },
        data_ev("head"),
        OutEvent::Cut {
            skipped: 100,
            sgr: b"\x1b[31m".to_vec(),
        },
        data_ev("tail"),
    ]);
    match body {
        crabitty_plugin_rpc::views::Body::Output(o) => {
            assert_eq!(o.cols, 90);
            assert_eq!(o.bytes, b"head");
            let t = o.tail.unwrap();
            assert_eq!(t.skipped, 100);
            assert_eq!(t.bytes, b"\x1b[31mtail");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn output_search_is_sliced_and_resumable() {
    let data = temp_dir("q-outsearch");
    let mut w = W::new(&data, "log2", T0, RUN);
    w.cmd_out(1, 1, "make", 0, None, Some("big"));
    w.cmd_out(1, 2, "ls", 0, None, Some("small"));
    let mut out = FakeOut {
        delay: Duration::from_millis(30),
        per_page: 1,
        ..FakeOut::default()
    };
    let mut big: Vec<OutEvent> = (0..40)
        .map(|i| data_ev(&format!("compiling crate {i}\n")))
        .collect();
    big.push(data_ev(
        "\x1b[1;31merror\x1b[0m: Needle not found in crate\n",
    ));
    out.frames.insert("big".into(), big);
    out.frames
        .insert("small".into(), vec![data_ev("a.txt b.txt\n")]);
    let mut e = Engine::new(&data, Arc::new(out));
    // A page of one event per call, 30 ms each: one slice of 50 ms cannot
    // read the whole output.
    let f = Filter {
        output: true,
        ..words("needle")
    };
    let mut slices = 0;
    let mut cur: Option<String> = None;
    let hit = loop {
        slices += 1;
        assert!(slices < 100, "the search never ends");
        let t = Instant::now();
        let h = e
            .search_for(
                &f,
                cur.as_deref(),
                10,
                usize::MAX,
                Duration::from_millis(50),
            )
            .unwrap();
        assert!(
            t.elapsed() < Duration::from_millis(400),
            "{:?}",
            t.elapsed()
        );
        if let Some(r) = h.rows.first() {
            break r.clone();
        }
        assert!(!h.done, "found nothing");
        cur = h.next;
    };
    assert!(slices > 1, "the search was sliced");
    assert_eq!(hit.command.as_deref(), Some("make"));
    assert_eq!(
        hit.excerpt.as_deref(),
        Some("error: Needle not found in crate")
    );
    // The text of the command matters too: a word in the command and a
    // word in the output.
    let both = Filter {
        output: true,
        ..words("ls b.txt")
    };
    let h = e
        .search_for(&both, None, 10, usize::MAX, Duration::from_secs(5))
        .unwrap();
    assert_eq!(h.rows.len(), 1);
    assert_eq!(h.rows[0].command.as_deref(), Some("ls"));
    // Without the switch nothing in output is searched.
    assert!(
        e.search(&words("needle"), None, 10)
            .unwrap()
            .rows
            .is_empty()
    );
}

#[test]
fn an_index_that_lies_is_rebuilt() {
    let data = temp_dir("q-lies");
    let mut w = W::new(&data, "log2", T0, RUN);
    for i in 1..=50u64 {
        w.cmd(1, i, &format!("job {i}"), 0, None);
    }
    let mut e = engine(&data);
    let truth = e.search(&words("job"), None, 500).unwrap();
    assert_eq!(truth.rows.len(), 50);
    let rows = data.join(index::INDEX_DIR).join("log2.rows");
    let text = data.join(index::INDEX_DIR).join("log2.text");
    // 1: a command's row points at another record (its offset moved).
    let mut b = std::fs::read(&rows).unwrap();
    let r0 = (0..50)
        .map(|i| index::HEADER + i * index::ROW)
        .filter(|&o| b[o + 20] & 3 == index::kind::COMMAND as u8)
        .nth(5)
        .unwrap();
    b[r0 + 56] = b[r0 + 56].wrapping_add(1);
    std::fs::write(&rows, &b).unwrap();
    // A fresh engine (another process) reads the lying files.
    let mut e = engine(&data);
    assert_eq!(e.search(&words("job"), None, 500).unwrap(), truth);
    assert!(e.index("log2").unwrap().rebuilds >= 1);
    // 2: the header names a last record that is not there.
    let mut b = std::fs::read(&rows).unwrap();
    b[64] ^= 0xff;
    std::fs::write(&rows, &b).unwrap();
    let mut e = engine(&data);
    assert_eq!(e.search(&words("job"), None, 500).unwrap(), truth);
    // 3: the text file lies (another command's words): the index may miss
    // a row until it is rebuilt, but it never shows what the log does not
    // say.
    let t = std::fs::read_to_string(&text).unwrap();
    std::fs::write(&text, t.replace("job 7", "zzz 7")).unwrap();
    let mut e = engine(&data);
    let h = e.search(&words("zzz"), None, 500).unwrap();
    for r in &h.rows {
        assert!(r.command.as_deref().unwrap().starts_with("job"));
    }
    // 4: a different version: built again.
    let mut b = std::fs::read(&rows).unwrap();
    b[8] = 99;
    std::fs::write(&rows, &b).unwrap();
    let mut e = engine(&data);
    assert_eq!(e.search(&words("job"), None, 500).unwrap(), truth);
    // 5: missing files: built again.
    std::fs::remove_file(&rows).unwrap();
    let mut e = engine(&data);
    assert_eq!(e.search(&words("job"), None, 500).unwrap(), truth);
    // The index files are private.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let m = std::fs::metadata(&rows).unwrap().permissions().mode() & 0o777;
        assert_eq!(m, 0o600);
        let d = std::fs::metadata(data.join(index::INDEX_DIR))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(d, 0o700);
    }
}

#[test]
fn a_long_search_does_not_delay_events() {
    use crabitty_plugin_audit_log::reader::{Answer, Ask, Reader};
    let data = temp_dir("q-long");
    let mut w = W::new(&data, "log2", T0, RUN);
    for i in 1..=30u64 {
        w.cmd_out(1, i, &format!("build {i}"), 0, None, Some("slow"));
    }
    let mut out = FakeOut {
        delay: Duration::from_millis(40),
        ..FakeOut::default()
    };
    out.frames.insert(
        "slow".into(),
        (0..50)
            .map(|i| data_ev(&format!("output line {i}\n")))
            .collect(),
    );
    let reader = Reader::spawn(data.clone(), Arc::new(out)).unwrap();
    // A search through every output, which takes seconds.
    reader.ask(
        1,
        Ask::Search {
            filter: Filter {
                output: true,
                ..words("nowhere")
            },
            cursor: None,
            limit: 10,
            bytes: usize::MAX,
        },
    );
    // Meanwhile the writer keeps taking events at its own pace.
    let mut worst = Duration::ZERO;
    for i in 31..=80u64 {
        let t = Instant::now();
        w.cmd(2, i, &format!("typed {i}"), 0, None);
        worst = worst.max(t.elapsed());
    }
    assert!(worst < Duration::from_millis(250), "{worst:?}");
    // The search answers within one slice, with a cursor to go on.
    match reader.wait(1, Duration::from_secs(10)) {
        Some(Answer::Hits(h)) => assert!(!h.done && h.next.is_some()),
        other => panic!("{other:?}"),
    }
    // More than eight asks: the oldest waiting search is cancelled.
    for t in 10..20 {
        reader.ask(
            t,
            Ask::Search {
                filter: Filter {
                    output: true,
                    ..words("nowhere")
                },
                cursor: None,
                limit: 10,
                bytes: usize::MAX,
            },
        );
    }
    let mut cancelled = 0;
    let until = Instant::now() + Duration::from_secs(20);
    while Instant::now() < until && reader.outstanding() > 0 {
        for (_, a) in reader.take() {
            if a == Answer::Failed(crabitty_plugin_audit_log::query::QueryError::Cancelled) {
                cancelled += 1;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    for (_, a) in reader.take() {
        if a == Answer::Failed(crabitty_plugin_audit_log::query::QueryError::Cancelled) {
            cancelled += 1;
        }
    }
    assert!(cancelled >= 1, "{cancelled}");
}

#[test]
fn search_never_shows_unredacted_text() {
    use crabitty_plugin_audit_log::service::Service;
    use crabitty_plugin_audit_log::wit::{self, Event};
    let data = temp_dir("q-redact");
    let mut host = common::FakeHost::default();
    let mut svc = Service::new(&data);
    svc.handle(&mut host, "guest.activate", &common::activation());
    let secret = "hunter2-correct-horse";
    let batch = wit::encode_batch(&[Event::CommandFinished(wit::Command {
        command_line: Some(format!("mysql -u root --password={secret} prod")),
        finished: T0 + 5,
        started: Some(T0),
        pane: 3,
        ..Default::default()
    })]);
    svc.handle(&mut host, "guest.on-events", &batch);
    svc.handle(&mut host, "guest.deactivate", &[]);
    let mut e = engine(&data);
    assert!(e.search(&words(secret), None, 10).unwrap().rows.is_empty());
    assert!(
        e.search(&words("hunter2"), None, 10)
            .unwrap()
            .rows
            .is_empty()
    );
    let h = e.search(&words("mysql"), None, 10).unwrap();
    assert_eq!(h.rows.len(), 1);
    let c = h.rows[0].command.clone().unwrap();
    assert!(c.contains("[REDACTED") && !c.contains("hunter2"), "{c}");
    let d = e.details(&h.rows[0].id).unwrap();
    assert!(d.proof.lines.iter().all(|l| !l.contains("hunter2")));
    for f in std::fs::read_dir(data.join(index::INDEX_DIR)).unwrap() {
        let b = std::fs::read(f.unwrap().path()).unwrap();
        assert!(!b.windows(7).any(|x| x == b"hunter2"));
    }
}

#[test]
fn details_carry_a_proof_to_the_next_signature() {
    let data = temp_dir("q-details");
    let mut w = W::new(&data, "log2", T0, RUN);
    w.cmd(1, 1, "uptime", 0, None);
    let mut e = engine(&data);
    let id = e.search(&words("uptime"), None, 5).unwrap().rows[0]
        .id
        .clone();
    let d = e.details(&id).unwrap();
    assert_eq!(
        d.proof.state,
        crabitty_plugin_audit_log::query::ProofState::NotSignedYet
    );
    w.log.checkpoint("periodic").unwrap();
    let d = e.details(&id).unwrap();
    match &d.proof.state {
        crabitty_plugin_audit_log::query::ProofState::Signed(k) => {
            assert_eq!(*k, signer().public_hex());
        }
        other => panic!("{other:?}"),
    }
    let r0 = record::parse_line(d.proof.lines[0].as_bytes()).unwrap();
    assert_eq!(r0.seq, d.seq);
    assert_eq!(r0.str("command"), Some("uptime"));
    // A row id that names nothing, or is not a row id at all.
    assert!(e.details("local|log2|0|9999").is_err());
    assert!(e.details("../../etc/passwd").is_err());
    let _ = body::checkpoint;
}

/// The scale the design assumed: 450 000 commands in 90 days. Run once in
/// release on the CI host (this package's `query` test, `--release`,
/// `-- --ignored --nocapture`); it prints the times and the peak memory.
#[test]
#[ignore = "a measurement: release build, about a minute"]
fn search_at_scale() {
    let data = temp_dir("q-scale");
    let n: u64 = 450_000;
    let span = 90 * crabitty_plugin_audit_log::clock::DAY_MS;
    let step = span / n;
    let clock = ManualClock::new(T0);
    let st = DirStore::new(data.join("log2")).unwrap();
    let (mut log, _) = AuditLog::open(
        Box::new(st),
        Box::new(clock.clone()),
        LogConfig {
            version: record::V2,
            retention_days: 3650,
            ..LogConfig::default()
        },
        Some(signer()),
    )
    .unwrap();
    let t = Instant::now();
    for i in 0..n {
        clock.advance(step);
        let now = T0 + (i + 1) * step;
        let b = body2::Begin {
            run: format!("{:016x}", 0x1000 + i / 5000),
            pane: i % 24,
            tab: i % 6,
            window: i % 4,
            cmd: i + 1,
            session_name: Some(format!("session-{}", i % 2)),
            window_title: Some(format!("window {}", i % 4)),
            tab_title: Some(format!("tab {}", i % 6)),
            command: Some(format!(
                "git -C /srv/repo-{} log --oneline -n {} && make target-{}",
                i % 300,
                i % 50,
                i % 5000
            )),
            cwd: Some(format!("/home/alice/src/project-{}", i % 40)),
            host: Some(format!("host{}", i % 8)),
            user: Some("alice".into()),
            started: now - 3,
            ..Default::default()
        };
        let e = body2::End {
            state: "finished".into(),
            exit: Some((i % 7 == 0) as i64),
            finished: now,
            duration_ms: Some(3),
            elevated: (i % 97 == 0).then(|| "root".to_owned()),
            ..Default::default()
        };
        log.append(&body2::command(&b, &e, &body2::OutRef::off()))
            .unwrap();
    }
    log.close().unwrap();
    let wrote = t.elapsed();
    let mut e = engine(&data);
    let t = Instant::now();
    e.refresh().unwrap();
    let built = t.elapsed();
    let time = |e: &mut Engine, f: &Filter, limit: usize| {
        let mut best = Duration::MAX;
        let mut rows = 0;
        for _ in 0..3 {
            let t = Instant::now();
            let h = e
                .search_for(f, None, limit, usize::MAX, Duration::from_secs(60))
                .unwrap();
            best = best.min(t.elapsed());
            rows = h.rows.len();
        }
        (best, rows)
    };
    let missing = time(&mut e, &words("nowhere-to-be-found"), 500);
    let common_word = time(&mut e, &words("make"), 500);
    let two = time(&mut e, &words("repo-17 target-4321"), 500);
    let host = time(
        &mut e,
        &Filter {
            host: Some("host3".into()),
            elevated: true,
            ..Filter::default()
        },
        500,
    );
    let tl = {
        let t = Instant::now();
        let p = e
            .timeline(&format!("{:016x}", 0x1000 + 40), 5, &At::Newest, 200, 0)
            .unwrap();
        (t.elapsed(), p.rows.len())
    };
    let panes = {
        let t = Instant::now();
        let p = e.panes(None, None).unwrap();
        (t.elapsed(), p.len())
    };
    let hwm = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmHWM:"))
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let size = |name: &str| {
        std::fs::metadata(data.join(index::INDEX_DIR).join(name)).map_or(0, |m| m.len())
    };
    eprintln!(
        "scale: {n} commands written in {wrote:?}; index built in {built:?} \
         ({} rows bytes, {} text bytes)",
        size("log2.rows"),
        size("log2.text")
    );
    eprintln!("scale: a word in no command (every row read): {missing:?}");
    eprintln!("scale: a common word, a page of 500: {common_word:?}");
    eprintln!("scale: two rare words: {two:?}");
    eprintln!("scale: host and elevated: {host:?}");
    eprintln!("scale: a timeline page of 200: {tl:?}");
    eprintln!("scale: panes: {panes:?}");
    eprintln!("scale: peak memory of the test process: {hwm}");
    assert_eq!(missing.1, 0);
    assert_eq!(common_word.1, 500);
    let _ = std::fs::remove_dir_all(&data);
}
