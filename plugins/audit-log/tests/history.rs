//! The history tab answered by the service in process (plugins spec 32):
//! the query line's words, the panes of an empty search, a search that
//! finds the pane, its timeline with stored output written through the
//! output store from synthetic capture events, details with their verdict,
//! the actions, hosts, invalidation, and that nothing shown undoes
//! redaction.

mod common;

use std::time::{Duration, Instant};

use common::*;
use crabitty_plugin_audit_log::clock::LocalTime;
use crabitty_plugin_audit_log::history::{self, On, parse_query};
use crabitty_plugin_audit_log::query::ExitFilter;
use crabitty_plugin_audit_log::service::{Host, Service};
use crabitty_plugin_audit_log::wit::UiEvent;
use crabitty_plugin_rpc::api::WitError;
use crabitty_plugin_rpc::call::Response;
use crabitty_plugin_rpc::capture::{
    CaptureEvent, CommandBegin, CommandEnd, EndState, FullscreenSpan, HostKind, LostOutput,
    OutputCut, OutputData, RunDetails, names as cap,
};
use crabitty_plugin_rpc::value::Value;
use crabitty_plugin_rpc::views::{
    self as vw, BlockDetails, Body, Direction, FieldValue, Hits, Page, ViewStart, names,
};

const RUN: &str = "00000000000000aa";
const T: u64 = 1_764_300_000_000;

/// [`FakeHost`] as a window of plugin API 1.3: it says who it is, captures
/// output, has no background session service, opens channels to hosts
/// (which never answer) and remembers the view calls.
struct Win {
    inner: FakeHost,
    /// `channels3.open-host` gives this channel to hosts.
    chan: u64,
    /// Panes of a session window (`sessions.pane-info2` names a session).
    session_panes: Vec<u64>,
}

impl Host for Win {
    fn call(&mut self, name: &str, args: &[u8]) -> Result<Vec<u8>, String> {
        match name {
            cap::RUN_INFO => {
                self.inner.calls.push((name.to_owned(), args.to_vec()));
                Ok(Ok::<RunDetails, WitError>(RunDetails {
                    run: RUN.into(),
                    host: HostKind::Gui,
                    machine: "box1".into(),
                    user: "me".into(),
                    uid: Some(1000),
                    pid: 7,
                    exe: "/usr/bin/term".into(),
                    dev_build: false,
                })
                .to_bytes())
            }
            cap::OPEN_HOST => {
                self.inner.calls.push((name.to_owned(), args.to_vec()));
                let (alias, _, _) = <(Option<String>, String, String)>::from_bytes(args)
                    .map_err(|e| e.to_string())?;
                Ok(match alias {
                    None => Err::<u64, WitError>(WitError::Other(
                        "The background session service is not running.".into(),
                    ))
                    .to_bytes(),
                    Some(_) => {
                        self.chan += 1;
                        Ok::<u64, WitError>(self.chan).to_bytes()
                    }
                })
            }
            "sessions.pane-info2" => {
                let (pane,) = <(u64,)>::from_bytes(args).map_err(|e| e.to_string())?;
                let d = crabitty_plugin_rpc::remote::PaneDetails {
                    session: self.session_panes.contains(&pane).then_some(1),
                    ..Default::default()
                };
                Ok(Ok::<_, WitError>(d).to_bytes())
            }
            _ => self.inner.call(name, args),
        }
    }
}

fn win() -> Win {
    Win {
        inner: FakeHost::default(),
        chan: 100,
        session_panes: Vec::new(),
    }
}

/// A service activated in `dir` (format 2, output stored).
fn service(dir: &std::path::Path, h: &mut Win) -> Service {
    let mut svc = Service::new(dir).with_local_time(LocalTime::fixed(0));
    let r = svc.handle(h, "guest.activate", &activation());
    assert!(matches!(r, Response::Returned(_)), "{r:?}");
    svc
}

#[allow(clippy::too_many_arguments)]
fn begin(
    capture: u64,
    pane: u64,
    cmd: u64,
    line: &str,
    session: Option<&str>,
    at: u64,
) -> CaptureEvent {
    CaptureEvent::Begin(Box::new(CommandBegin {
        capture,
        run: RUN.into(),
        pane,
        tab: 1,
        window: 1,
        cmd,
        session_name: session.map(str::to_owned),
        window_title: Some("main window".into()),
        tab_title: Some("build".into()),
        command: Some(line.into()),
        cwd: Some("/srv/app".into()),
        host: Some("web1".into()),
        user: Some("alice".into()),
        started: at,
        cols: 80,
        rows: 24,
        ..CommandBegin::default()
    }))
}

fn data(capture: u64, pane: u64, bytes: &[u8]) -> CaptureEvent {
    CaptureEvent::Data(OutputData {
        capture,
        pane,
        ms: 1,
        bytes: bytes.to_vec(),
    })
}

fn end(capture: u64, pane: u64, exit: i32, at: u64, total: u64) -> CaptureEvent {
    CaptureEvent::End(CommandEnd {
        capture,
        pane,
        state: EndState::Finished,
        exit: Some(exit),
        finished: at,
        total_bytes: total,
        typed_by: vec!["local".into()],
    })
}

fn send(svc: &mut Service, h: &mut Win, batch: Vec<CaptureEvent>) {
    let r = svc.handle(h, cap::ON_CAPTURE_EVENTS, &(batch,).to_bytes());
    assert!(
        matches!(r, Response::Returned(ref b) if b.is_empty()),
        "{r:?}"
    ); // The records a command's end holds are written (as two seconds
    // later, or at the pane's next command).
    if let Some(rec) = svc.recorder_mut() {
        rec.write_held();
    }
}

/// One finished command in `pane` that wrote `out`.
fn command(
    svc: &mut Service,
    h: &mut Win,
    capture: u64,
    pane: u64,
    line: &str,
    out: &[u8],
    at: u64,
) {
    let mut b = vec![begin(capture, pane, capture, line, Some("work"), at)];
    for c in out.chunks(32 << 10) {
        b.push(data(capture, pane, c));
    }
    send(svc, h, b);
    send(
        svc,
        h,
        vec![end(capture, pane, 0, at + 5, out.len() as u64)],
    );
}

fn returned(r: Response) -> Vec<u8> {
    match r {
        Response::Returned(b) => b,
        other => panic!("{other:?}"),
    }
}

/// The fast timer, until the questions out are answered.
fn tick(svc: &mut Service, h: &mut Win) {
    let _ = svc.handle(h, "guest.on-timer", &3u64.to_bytes());
}

fn search_once(svc: &mut Service, h: &mut Win, q: &str) -> Result<Hits, String> {
    let b = returned(
        svc.handle(
            h,
            names::SEARCH,
            &(
                history::VIEW.to_owned(),
                q.to_owned(),
                None::<String>,
                100u32,
            )
                .to_bytes(),
        ),
    );
    vw::SearchResult::from_bytes(&b).unwrap()
}

/// A search asked again until nothing of this window's log is pending.
fn search(svc: &mut Service, h: &mut Win, q: &str) -> Hits {
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let hits = search_once(svc, h, q).expect("hits");
        let local_wait = hits
            .note
            .as_deref()
            .is_some_and(|n| n.contains("This window: still loading"));
        if !local_wait || Instant::now() > until {
            return hits;
        }
        std::thread::sleep(Duration::from_millis(20));
        tick(svc, h);
    }
}

fn timeline(
    svc: &mut Service,
    h: &mut Win,
    source: &str,
    anchor: Option<&str>,
    dir: Direction,
) -> Result<Page, String> {
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let b = returned(
            svc.handle(
                h,
                names::TIMELINE,
                &(
                    history::VIEW.to_owned(),
                    source.to_owned(),
                    anchor.map(str::to_owned),
                    dir,
                    50u32,
                )
                    .to_bytes(),
            ),
        );
        let p = vw::TimelineResult::from_bytes(&b).unwrap();
        match &p {
            Ok(page) if page.pending && Instant::now() < until => {
                std::thread::sleep(Duration::from_millis(20));
                tick(svc, h);
            }
            _ => return p,
        }
    }
}

fn details(
    svc: &mut Service,
    h: &mut Win,
    source: &str,
    block: &str,
) -> Result<BlockDetails, String> {
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let b = returned(
            svc.handle(
                h,
                names::DETAILS,
                &(
                    history::VIEW.to_owned(),
                    source.to_owned(),
                    block.to_owned(),
                )
                    .to_bytes(),
            ),
        );
        let d = vw::DetailsResult::from_bytes(&b).unwrap();
        match &d {
            Err(e) if e == history::DETAILS_LOADING && Instant::now() < until => {
                std::thread::sleep(Duration::from_millis(20));
                tick(svc, h);
            }
            _ => return d,
        }
    }
}

fn act(svc: &mut Service, h: &mut Win, source: &str, block: &str, a: &str) -> Result<(), String> {
    let b = returned(
        svc.handle(
            h,
            names::ON_VIEW_ACTION,
            &(
                history::VIEW.to_owned(),
                source.to_owned(),
                block.to_owned(),
                a.to_owned(),
            )
                .to_bytes(),
        ),
    );
    vw::OnViewActionResult::from_bytes(&b).unwrap()
}

/// The starts the plugin opened the view at.
fn opened(h: &Win) -> Vec<ViewStart> {
    h.inner
        .calls
        .iter()
        .filter(|(n, _)| n == names::OPEN_VIEW)
        .filter_map(|(_, a)| vw::OpenViewArgs::from_bytes(a).ok())
        .map(|(_, _, s)| s)
        .collect()
}

fn invalidated(h: &Win) -> Vec<Option<String>> {
    h.inner
        .calls
        .iter()
        .filter(|(n, _)| n == names::INVALIDATE)
        .filter_map(|(_, a)| vw::InvalidateArgs::from_bytes(a).ok())
        .map(|(_, s)| s)
        .collect()
}

fn output(b: &Body) -> &vw::Output {
    match b {
        Body::Output(o) => o,
        other => panic!("not output: {other:?}"),
    }
}

fn pane(p: u64) -> String {
    history::pane_id("local", RUN, p)
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// The core's own replay of a body (what the tab shows).
fn replayed(o: &vw::Output) -> String {
    use crabitty_core::views::{self as cv, replay};
    let core = cv::Output {
        bytes: o.bytes.clone(),
        cols: o.cols,
        cut_before: o.cut_before,
        tail: o.tail.as_ref().map(|t| cv::OutputTail {
            skipped: t.skipped,
            bytes: t.bytes.clone(),
        }),
    };
    let r = replay::replay_output(&core, &replay::ReplayLimits::default());
    String::from_utf8_lossy(&r.bytes).into_owned()
}

#[test]
fn the_query_lines_words() {
    let local = LocalTime::fixed(3600);
    let now = T;
    let q = |s: &str| parse_query(s, now, &local);
    // Free words, quoted words, keys in any case and order.
    let a = q("make  \"deploy prod\" HOST:web1 user:alice exit:fail elevated running");
    assert_eq!(a.filter.words, ["make", "deploy prod"]);
    assert_eq!(a.filter.host.as_deref(), Some("web1"));
    assert_eq!(a.filter.user.as_deref(), Some("alice"));
    assert_eq!(a.filter.exit, ExitFilter::Failed);
    assert!(a.filter.elevated && a.filter.running && !a.filter.output);
    for (s, e) in [
        ("exit:ok", ExitFilter::Ok),
        ("exit:failed", ExitFilter::Failed),
        ("exit:130", ExitFilter::Code(130)),
        ("exit:-1", ExitFilter::Code(-1)),
    ] {
        assert_eq!(q(s).filter.exit, e, "{s}");
    }
    let b = q("session:\"my work\" tab:build window:main out:Error on:here on:service on:proxmox");
    assert_eq!(b.filter.session.as_deref(), Some("my work"));
    assert_eq!(b.filter.tab.as_deref(), Some("build"));
    assert_eq!(b.filter.window.as_deref(), Some("main"));
    assert_eq!(b.filter.words, ["Error"]);
    assert!(b.filter.output);
    assert_eq!(b.on, [On::Here, On::Service, On::Host("proxmox".into())]);
    // Times: back from now, or local midnight of a day.
    assert_eq!(q("since:30m").filter.from, Some(now - 30 * 60_000));
    assert_eq!(q("since:2h").filter.from, Some(now - 2 * 3_600_000));
    assert_eq!(q("before:3d").filter.to, Some(now - 3 * 86_400_000));
    let day = q("since:2026-11-28").filter.from.unwrap();
    assert_eq!(
        day,
        20_785 * 86_400_000 - 3_600_000,
        "local midnight at +01:00"
    );
    // Unknown keys, bad values and quoted flags are plain words.
    let c = q("foo:bar exit:maybe since:soon \"running\" on: :x");
    assert_eq!(
        c.filter.words,
        [
            "foo:bar",
            "exit:maybe",
            "since:soon",
            "running",
            "on:",
            ":x"
        ]
    );
    assert_eq!(c.filter.exit, ExitFilter::Any);
    assert!(!c.filter.running && c.on.is_empty());
    // Bounded: at most 16 words, from at most 256 characters.
    let long = (0..40)
        .map(|i| format!("w{i}"))
        .collect::<Vec<_>>()
        .join(" ");
    assert_eq!(q(&long).filter.words.len(), 16);
    let huge = format!("{} tail", "x".repeat(400));
    assert_eq!(q(&huge).filter.words, ["x".repeat(128)]);
    // Empty is empty.
    assert!(q("  ").is_empty());
    assert_eq!(history::quoted("/srv/my app"), "\"/srv/my app\"");
    assert_eq!(history::quoted("/srv/app"), "/srv/app");
}

#[test]
fn an_empty_search_lists_panes_newest_first_then_hosts() {
    let dir = temp_dir("hist-panes");
    let mut h = win();
    let mut svc = service(&dir, &mut h);
    command(&mut svc, &mut h, 1, 1, "ls", b"a\n", T);
    command(&mut svc, &mut h, 2, 2, "make", b"b\n", T + 1000);
    command(&mut svc, &mut h, 3, 3, "cargo test", b"c\n", T + 2000);
    command(&mut svc, &mut h, 4, 1, "pwd", b"d\n", T + 3000);
    // A host added through the form.
    let _ = svc.handle(
        &mut h,
        "guest.on-ui",
        &UiEvent::Submitted(
            "add-host".into(),
            "add".into(),
            vec![("alias".into(), "proxmox".into())],
        )
        .to_bytes(),
    );
    let hits = search(&mut svc, &mut h, "");
    let sources: Vec<&str> = hits.hits.iter().map(|x| x.source.as_str()).collect();
    assert_eq!(
        sources,
        [
            pane(1).as_str(),
            pane(3).as_str(),
            pane(2).as_str(),
            "host:proxmox",
            history::ADD_HOST
        ]
    );
    let first = &hits.hits[0];
    assert_eq!(first.title, "work \u{b7} pane 1");
    assert_eq!(first.block, None);
    assert!(
        first.detail.as_deref().unwrap().starts_with("2 commands"),
        "{first:?}"
    );
    assert_eq!(first.at, Some(T + 3000));
    assert!(first.badges.contains(&"this computer".to_owned()));
    let host = &hits.hits[3];
    assert_eq!(host.title, "proxmox");
    assert_eq!(host.detail.as_deref(), Some("Connecting\u{2026}"));
    assert_eq!(hits.hits[4].title, history::ADD_HOST_TITLE);
    // The session service does not run here: nothing is said about it.
    assert_eq!(hits.note.as_deref(), Some(history::NOTE_EMPTY));
    // The form's action opened the tab at an empty search.
    assert!(opened(&h).contains(&ViewStart::Search(String::new())));
    // A host's page and its details: its sentences and what can be done.
    let p = timeline(&mut svc, &mut h, "host:proxmox", None, Direction::Older).unwrap();
    assert_eq!(p.blocks.len(), 1);
    let d = details(&mut svc, &mut h, "host:proxmox", history::PAGE_BLOCK).unwrap();
    let note = d.fields.iter().find(|(l, _)| l == "Note").unwrap();
    assert!(matches!(&note.1, FieldValue::Text(t) if t.starts_with("This holds only what ran")));
    assert_eq!(d.actions[0].1, "Stop reading this computer");
    // Stopping: the host is gone from the list.
    act(
        &mut svc,
        &mut h,
        "host:proxmox",
        history::PAGE_BLOCK,
        history::action::REMOVE,
    )
    .unwrap();
    let hits = search(&mut svc, &mut h, "");
    assert!(!hits.hits.iter().any(|x| x.source == "host:proxmox"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_search_finds_the_pane_that_ran_a_command() {
    let dir = temp_dir("hist-find");
    let mut h = win();
    let mut svc = service(&dir, &mut h);
    for p in 1..=6 {
        command(
            &mut svc,
            &mut h,
            p,
            p,
            &format!("echo pane{p}"),
            b"x\n",
            T + p,
        );
    }
    command(&mut svc, &mut h, 10, 4, "deploy prod", b"done\n", T + 100);
    let hits = search(&mut svc, &mut h, "deploy");
    assert_eq!(hits.hits.len(), 1, "{hits:?}");
    let hit = &hits.hits[0];
    assert_eq!(hit.source, pane(4));
    assert_eq!(hit.title, "deploy prod");
    let detail = hit.detail.as_deref().unwrap();
    assert!(
        detail.contains("session work") && detail.contains("pane 4"),
        "{detail}"
    );
    assert!(detail.contains("account alice"), "{detail}");
    assert_eq!(hit.excerpt.as_deref(), Some("/srv/app"));
    assert!(hit.block.is_some());
    // Narrowed by a key word.
    assert_eq!(search(&mut svc, &mut h, "echo user:bob").hits.len(), 0);
    assert_eq!(search(&mut svc, &mut h, "echo user:alice").hits.len(), 6);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn enter_on_a_hit_opens_that_panes_timeline_at_the_command() {
    let dir = temp_dir("hist-enter");
    let mut h = win();
    let mut svc = service(&dir, &mut h);
    command(&mut svc, &mut h, 1, 2, "one", b"1\n", T);
    command(&mut svc, &mut h, 2, 3, "elsewhere", b"x\n", T + 1);
    command(&mut svc, &mut h, 3, 2, "two", b"2\n", T + 2);
    command(&mut svc, &mut h, 4, 2, "three", b"3\n", T + 3);
    let hits = search(&mut svc, &mut h, "two");
    let hit = hits.hits[0].clone();
    // The ids round trip through the tab.
    let block = hit.block.clone().unwrap();
    let p = timeline(
        &mut svc,
        &mut h,
        &hit.source,
        Some(&block),
        Direction::Around,
    )
    .unwrap();
    let commands: Vec<&str> = p.blocks.iter().map(|b| b.command.as_str()).collect();
    assert!(commands.ends_with(&["one", "two", "three"]), "{commands:?}");
    assert!(!commands.contains(&"elsewhere"));
    assert!(p.blocks.iter().any(|b| b.id == block));
    assert_eq!(p.title, "work \u{b7} pane 2");
    // Older from the first block, newer from the last: the anchor is not
    // given again.
    let older = timeline(
        &mut svc,
        &mut h,
        &hit.source,
        Some(&block),
        Direction::Older,
    )
    .unwrap();
    assert!(older.blocks.iter().all(|b| b.id != block));
    assert!(older.blocks.iter().any(|b| b.command == "one"));
    let newer = timeline(
        &mut svc,
        &mut h,
        &hit.source,
        Some(&block),
        Direction::Newer,
    )
    .unwrap();
    assert_eq!(
        newer
            .blocks
            .iter()
            .map(|b| b.command.as_str())
            .collect::<Vec<_>>(),
        ["three"]
    );
    // A pane hit (no block): the newest commands.
    let newest = timeline(&mut svc, &mut h, &hit.source, None, Direction::Older).unwrap();
    assert_eq!(newest.blocks.last().unwrap().command, "three");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_timeline_page_carries_stored_output_with_its_colours() {
    let dir = temp_dir("hist-colour");
    let mut h = win();
    let mut svc = service(&dir, &mut h);
    command(
        &mut svc,
        &mut h,
        1,
        1,
        "make",
        b"plain \x1b[31mred\x1b[0m\r\nnext\r\n",
        T,
    );
    let p = timeline(&mut svc, &mut h, &pane(1), None, Direction::Older).unwrap();
    let b = p.blocks.iter().find(|b| b.command == "make").unwrap();
    let o = output(&b.body);
    assert_eq!(o.cols, 80, "the width at the start");
    assert!(contains(&o.bytes, b"\x1b[31mred\x1b[0m"), "{:?}", o.bytes);
    assert!(o.tail.is_none());
    assert!(!p.pending);
    let shown = replayed(o);
    assert!(shown.contains("red") && shown.contains("next"), "{shown:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_cut_a_full_screen_program_and_lost_output_read_as_the_models_markers() {
    let dir = temp_dir("hist-marks");
    let mut h = win();
    let mut svc = service(&dir, &mut h);
    send(
        &mut svc,
        &mut h,
        vec![
            begin(1, 1, 1, "build", None, T),
            data(1, 1, b"head line\r\n"),
            CaptureEvent::Cut(OutputCut {
                capture: 1,
                pane: 1,
                skipped: 3 << 20,
                sgr: b"\x1b[0m\x1b[1m".to_vec(),
            }),
            data(1, 1, b"tail line\r\n"),
            CaptureEvent::Lost(LostOutput {
                pane: 1,
                capture: Some(1),
                bytes: 7,
            }),
            data(1, 1, b"after loss\r\n"),
            end(1, 1, 0, T + 5, 4 << 20),
        ],
    );
    send(
        &mut svc,
        &mut h,
        vec![
            begin(2, 1, 2, "vim notes", None, T + 10),
            data(2, 1, b"opening\r\n"),
            CaptureEvent::Fullscreen(FullscreenSpan {
                capture: 2,
                pane: 1,
                ms: 4000,
                bytes: 9000,
            }),
            end(2, 1, 0, T + 20, 9100),
        ],
    );
    let p = timeline(&mut svc, &mut h, &pane(1), None, Direction::Older).unwrap();
    let build = p.blocks.iter().find(|b| b.command == "build").unwrap();
    let o = output(&build.body);
    let tail = o.tail.as_ref().expect("a tail after the cut");
    assert_eq!(tail.skipped, (3 << 20) + 7, "the cut and the lost bytes");
    assert!(
        tail.bytes.starts_with(b"\x1b[0m\x1b[1m"),
        "the colour state first"
    );
    let shown = replayed(o);
    assert!(shown.contains("head line") && shown.contains("tail line"));
    assert!(shown.contains("3.0 MiB not stored"), "{shown:?}");
    let vim = p.blocks.iter().find(|b| b.command == "vim notes").unwrap();
    let shown = replayed(output(&vim.body));
    assert!(shown.contains("opening"));
    assert!(
        shown.contains(crabitty_core::views::replay::FULL_SCREEN_NOTE),
        "{shown:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_page_keeps_within_four_mebibytes() {
    let dir = temp_dir("hist-big");
    let mut h = win();
    let mut svc = service(&dir, &mut h);
    let line = format!("{}\r\n", "y".repeat(126));
    let big: Vec<u8> = line.repeat((800 << 10) / line.len()).into_bytes();
    for i in 0..7 {
        command(
            &mut svc,
            &mut h,
            i + 1,
            1,
            &format!("dump {i}"),
            &big,
            T + i,
        );
    }
    let p = timeline(&mut svc, &mut h, &pane(1), None, Direction::Older).unwrap();
    // The run's start is a block of its own, before the commands.
    let cmds: Vec<_> = p
        .blocks
        .iter()
        .filter(|b| b.command.starts_with("dump"))
        .collect();
    assert_eq!(cmds.len(), 7);
    let sizes: usize = cmds
        .iter()
        .map(|b| match &b.body {
            Body::Output(o) => o.bytes.len() + o.tail.as_ref().map_or(0, |t| t.bytes.len()),
            _ => 0,
        })
        .sum();
    assert!(sizes <= 4 << 20, "{sizes}");
    // Counted from the newest: the oldest are told to open details.
    assert!(matches!(&cmds[0].body, Body::Missing(m) if m == history::NOT_SHOWN));
    assert!(matches!(&cmds[6].body, Body::Output(_)));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_running_command_is_the_last_block() {
    let dir = temp_dir("hist-running");
    let mut h = win();
    let mut svc = service(&dir, &mut h);
    command(&mut svc, &mut h, 1, 1, "first", b"ok\n", T);
    send(
        &mut svc,
        &mut h,
        vec![
            begin(2, 1, 2, "tail -f app.log", None, T + 10),
            data(2, 1, b"so far\r\n"),
        ],
    );
    let p = timeline(&mut svc, &mut h, &pane(1), None, Direction::Older).unwrap();
    let last = p.blocks.last().unwrap();
    assert_eq!(last.command, "tail -f app.log");
    assert!(last.badges.contains(&"running".to_owned()));
    assert!(contains(&output(&last.body).bytes, b"so far"));
    // The empty search marks the pane as running. Which panes run is a
    // question of its own after the list of panes, and its answer may
    // come with the next refresh (seen once on Windows): asked again for
    // a bounded time.
    let until = Instant::now() + Duration::from_secs(10);
    let mut hits = search(&mut svc, &mut h, "");
    while !hits.hits[0].badges.contains(&"running".to_owned()) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
        tick(&mut svc, &mut h);
        hits = search(&mut svc, &mut h, "");
    }
    assert!(
        hits.hits[0].badges.contains(&"running".to_owned()),
        "{:?}",
        hits.hits[0]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn details_list_the_fields_in_order_and_the_verdict() {
    let dir = temp_dir("hist-details");
    let mut h = win();
    let mut svc = service(&dir, &mut h);
    command(&mut svc, &mut h, 1, 5, "make release", b"built\n", T);
    // A signed checkpoint after it.
    let _ = svc.handle(
        &mut h,
        "guest.run-action",
        &(
            "verify".to_owned(),
            None::<String>,
            crabitty_plugin_rpc::api::ActionContext::default(),
        )
            .to_bytes(),
    );
    let hit = search(&mut svc, &mut h, "release").hits[0].clone();
    let d = details(&mut svc, &mut h, &hit.source, hit.block.as_deref().unwrap()).unwrap();
    assert_eq!(d.title, "make release");
    let labels: Vec<&str> = d.fields.iter().map(|(l, _)| l.as_str()).collect();
    let order = [
        "Command",
        "Started",
        "Ended",
        "Took",
        "Exit status",
        "How it ended",
        "Folder",
        "Host",
        "Account",
        "Session",
        "Window",
        "Tab",
        "Profile",
        "Elevated",
        "Typed by",
        "Pane",
        "Run",
        "Hidden by redaction",
        "Output",
        "Record",
    ];
    let mut at = 0;
    for l in &labels {
        let i = order
            .iter()
            .position(|o| o == l)
            .unwrap_or_else(|| panic!("{l}"));
        assert!(i >= at, "{labels:?}");
        at = i;
    }
    assert!(labels.starts_with(&["Command", "Started", "Ended"]));
    assert!(matches!(d.fields[1].1, FieldValue::Time(t) if t == T));
    let record = &d.fields.last().unwrap().1;
    assert!(
        matches!(record, FieldValue::Text(t) if t.contains("in its log. Verified: signed by this computer's audit key")),
        "{record:?}"
    );
    let output = d.fields.iter().find(|(l, _)| l == "Output").unwrap();
    assert!(matches!(&output.1, FieldValue::Text(t) if t.starts_with("Stored, 6 bytes written")));
    let acts: Vec<&str> = d.actions.iter().map(|(_, l)| l.as_str()).collect();
    assert_eq!(
        acts,
        [
            "Show this pane's history",
            "Search this folder",
            "Search this host",
            "Search this session",
            "Search this account"
        ]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_actions_open_the_view_at_a_search() {
    let dir = temp_dir("hist-actions");
    let mut h = win();
    let mut svc = service(&dir, &mut h);
    command(&mut svc, &mut h, 1, 2, "rsync -a out/ web1:", b"", T);
    let hit = search(&mut svc, &mut h, "rsync").hits[0].clone();
    let block = hit.block.clone().unwrap();
    let _ = details(&mut svc, &mut h, &hit.source, &block).unwrap();
    for a in ["folder", "host", "session", "user", "pane"] {
        act(&mut svc, &mut h, &hit.source, &block, a).unwrap();
    }
    assert_eq!(
        opened(&h),
        [
            ViewStart::Search("/srv/app".into()),
            ViewStart::Search("host:web1".into()),
            ViewStart::Search("session:work".into()),
            ViewStart::Search("user:alice".into()),
            ViewStart::Timeline(hit.source.clone(), Some(block.clone())),
        ]
    );
    // The opened searches find the command again.
    assert_eq!(search(&mut svc, &mut h, "session:work").hits.len(), 1);
    assert!(act(&mut svc, &mut h, &hit.source, &block, "nonsense").is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn output_whose_key_is_gone_reads_as_its_sentence() {
    let dir = temp_dir("hist-key");
    {
        let mut h = win();
        let mut svc = service(&dir, &mut h);
        assert!(
            h.inner.secrets.contains_key("output-key-v1"),
            "output is sealed"
        );
        command(
            &mut svc,
            &mut h,
            1,
            1,
            "cat secret.txt",
            b"sealed text\n",
            T,
        );
        svc.quit(&mut h);
    }
    // Another run whose keyring lost the key (a new one is made).
    let mut h = win();
    let mut svc = service(&dir, &mut h);
    let p = timeline(&mut svc, &mut h, &pane(1), None, Direction::Older).unwrap();
    let b = p
        .blocks
        .iter()
        .find(|b| b.command == "cat secret.txt")
        .unwrap();
    assert!(
        matches!(&b.body, Body::Missing(m) if m == "Stored, but it cannot be read: its key is not in the keyring."),
        "{:?}",
        b.body
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_source_still_loading_does_not_hold_the_page() {
    let dir = temp_dir("hist-loading");
    let mut h = win();
    let mut svc = service(&dir, &mut h);
    command(&mut svc, &mut h, 1, 1, "deploy", b"x\n", T);
    let _ = svc.handle(
        &mut h,
        "guest.on-ui",
        &UiEvent::Submitted(
            "add-host".into(),
            "add".into(),
            vec![("alias".into(), "proxmox".into())],
        )
        .to_bytes(),
    );
    let hits = search(&mut svc, &mut h, "deploy");
    assert_eq!(hits.hits.len(), 1, "{hits:?}");
    assert!(hits.pending);
    assert!(
        hits.note
            .as_deref()
            .unwrap()
            .contains("proxmox: still loading."),
        "{:?}",
        hits.note
    );
    // A bad alias is refused in the form.
    let n = h.inner.calls.len();
    let _ = svc.handle(
        &mut h,
        "guest.on-ui",
        &UiEvent::Submitted(
            "add-host".into(),
            "add".into(),
            vec![("alias".into(), "-oProxyCommand=x".into())],
        )
        .to_bytes(),
    );
    assert!(
        h.inner.calls[n..]
            .iter()
            .any(|(c, a)| c == "ui.show-form-panel" && contains(a, b"This is not an SSH alias."))
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_log_growing_invalidates_the_panes_source() {
    let dir = temp_dir("hist-grow");
    let mut h = win();
    let mut svc = service(&dir, &mut h);
    command(&mut svc, &mut h, 1, 2, "first", b"", T);
    assert!(
        invalidated(&h).is_empty(),
        "no view open, nothing asked again"
    );
    let _ = timeline(&mut svc, &mut h, &pane(2), None, Direction::Older).unwrap();
    send(
        &mut svc,
        &mut h,
        vec![begin(2, 2, 2, "second", None, T + 10)],
    );
    assert!(
        invalidated(&h).contains(&Some(pane(2))),
        "{:?}",
        invalidated(&h)
    );
    // The timeline asked again follows the running pane.
    let p = timeline(&mut svc, &mut h, &pane(2), None, Direction::Older).unwrap();
    assert_eq!(p.blocks.last().unwrap().command, "second");
    // Closed: nothing is asked again.
    let _ = svc.handle(
        &mut h,
        names::ON_VIEW_CLOSED,
        &(history::VIEW.to_owned(),).to_bytes(),
    );
    let n = invalidated(&h).len();
    send(&mut svc, &mut h, vec![end(2, 2, 0, T + 20, 0)]);
    assert_eq!(invalidated(&h).len(), n);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_bad_source_id_is_refused_with_a_sentence() {
    let dir = temp_dir("hist-bad");
    let mut h = win();
    let mut svc = service(&dir, &mut h);
    for bad in [
        "nonsense",
        "local|zz|1",
        "../x|00000000000000aa|1",
        "host:a b",
    ] {
        assert_eq!(
            timeline(&mut svc, &mut h, bad, None, Direction::Older),
            Err(history::BAD_SOURCE.to_owned()),
            "{bad}"
        );
        assert_eq!(
            details(&mut svc, &mut h, bad, "b"),
            Err(history::BAD_SOURCE.to_owned())
        );
        assert!(act(&mut svc, &mut h, bad, "b", "pane").is_err());
    }
    // Another view is not this plugin's.
    let b = returned(svc.handle(
        &mut h,
        names::SEARCH,
        &("other".to_owned(), String::new(), None::<String>, 10u32).to_bytes(),
    ));
    assert!(vw::SearchResult::from_bytes(&b).unwrap().is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn nothing_shown_is_unredacted() {
    let dir = temp_dir("hist-redact");
    let mut h = win();
    let mut svc = service(&dir, &mut h);
    command(
        &mut svc,
        &mut h,
        1,
        1,
        "export GITHUB_TOKEN=s3cr3tvalue99",
        b"export GITHUB_TOKEN=s3cr3tvalue99\r\n",
        T,
    );
    let mut seen = Vec::new();
    let hits = search(&mut svc, &mut h, "GITHUB_TOKEN");
    assert_eq!(hits.hits.len(), 1);
    seen.extend(hits.to_bytes());
    let hit = hits.hits[0].clone();
    seen.extend(search(&mut svc, &mut h, "").to_bytes());
    let p = timeline(
        &mut svc,
        &mut h,
        &hit.source,
        hit.block.as_deref(),
        Direction::Around,
    );
    let p = p.unwrap();
    let b = p
        .blocks
        .iter()
        .find(|b| b.command.contains("GITHUB"))
        .unwrap();
    assert!(contains(&output(&b.body).bytes, b"[REDACTED"), "{b:?}");
    seen.extend(p.to_bytes());
    seen.extend(
        details(&mut svc, &mut h, &hit.source, hit.block.as_deref().unwrap())
            .unwrap()
            .to_bytes(),
    );
    assert!(!contains(&seen, b"s3cr3tvalue99"));
    // Nor does a search for the secret find it.
    assert!(search(&mut svc, &mut h, "s3cr3tvalue99").hits.is_empty());
    assert!(
        search(&mut svc, &mut h, "out:s3cr3tvalue99")
            .hits
            .is_empty()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A batch of capture events as the host sends it, with no stand-in for
/// time passing (records a command's end holds stay held).
fn send_now(svc: &mut Service, h: &mut Win, batch: Vec<CaptureEvent>) {
    let r = svc.handle(h, cap::ON_CAPTURE_EVENTS, &(batch,).to_bytes());
    assert!(matches!(r, Response::Returned(_)), "{r:?}");
}

/// The delays of the one-shot timers the plugin started.
fn one_shot_timers(h: &Win) -> Vec<u32> {
    h.inner
        .calls
        .iter()
        .filter(|(n, _)| n == "timers.start")
        .filter_map(|(_, a)| <(u32, bool)>::from_bytes(a).ok())
        .filter(|(_, repeat)| !repeat)
        .map(|(d, _)| d)
        .collect()
}

#[test]
fn a_held_record_written_later_has_the_open_tab_ask_again() {
    // A command's record waits at its end for the pane's next command
    // line; when it is written later (here as by the timer), the open
    // tab asks that pane again, so the command no longer reads as
    // running.
    let dir = temp_dir("hist-held");
    let mut h = win();
    let mut svc = service(&dir, &mut h);
    command(&mut svc, &mut h, 1, 2, "first", b"", T);
    let _ = timeline(&mut svc, &mut h, &pane(2), None, Direction::Older).unwrap();
    send_now(
        &mut svc,
        &mut h,
        vec![
            begin(2, 2, 2, "second", None, T + 10),
            data(2, 2, b"out\n"),
            end(2, 2, 0, T + 20, 4),
        ],
    );
    assert!(svc.recorder().unwrap().holding());
    assert!(
        one_shot_timers(&h).contains(&2100),
        "{:?}",
        one_shot_timers(&h)
    );
    let n = invalidated(&h).len();
    svc.recorder_mut().unwrap().write_held();
    let r = svc.handle(&mut h, "guest.on-timer", &[]);
    assert!(matches!(r, Response::Returned(_)), "{r:?}");
    assert!(
        invalidated(&h)[n..].contains(&Some(pane(2))),
        "{:?}",
        invalidated(&h)
    );
    // The timeline asked again shows the command ended, with its output.
    let p = timeline(&mut svc, &mut h, &pane(2), None, Direction::Older).unwrap();
    assert_eq!(p.blocks.last().unwrap().command, "second");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_session_panes_command_has_the_service_asked_again() {
    // Pane 9 belongs to a session: the background session service logs
    // it. When its next command starts there, the service has written
    // the previous one: the open tab asks the service again at once. When
    // a command ends, the service writes it within its hold: the tab asks
    // again once that time has passed, not before.
    let dir = temp_dir("hist-service-grew");
    let mut h = win();
    h.session_panes = vec![9];
    let mut svc = service(&dir, &mut h);
    command(&mut svc, &mut h, 1, 2, "first", b"", T);
    let _ = timeline(&mut svc, &mut h, &pane(2), None, Direction::Older).unwrap();
    let n = invalidated(&h).len();
    send_now(
        &mut svc,
        &mut h,
        vec![begin(5, 9, 1, "remote", None, T + 10)],
    );
    assert!(
        invalidated(&h)[n..].contains(&None),
        "{:?}",
        invalidated(&h)
    );
    let t = one_shot_timers(&h).len();
    send_now(&mut svc, &mut h, vec![end(5, 9, 0, T + 20, 0)]);
    let timers = one_shot_timers(&h);
    assert_eq!(timers.len(), t + 1, "{timers:?}");
    assert_eq!(timers.last(), Some(&2500));
    // A timer that fires before then (the regular tick) asks nothing yet.
    let n = invalidated(&h).len();
    let _ = svc.handle(&mut h, "guest.on-timer", &[]);
    assert_eq!(invalidated(&h).len(), n);
    // The window's own recorder holds nothing of pane 9.
    assert!(!svc.recorder().unwrap().holding());
    let _ = std::fs::remove_dir_all(&dir);
}
