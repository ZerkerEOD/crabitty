//! The history tab answered by the service in process (plugins spec 32):
//! the query line's words, the panes of an empty search, a search that
//! finds the pane, its timeline with stored output written through the
//! output store from synthetic capture events, details with their verdict,
//! the actions, hosts, invalidation, and that nothing shown undoes
//! redaction. Then which computers a search reads: the first hit that
//! says so, the page Enter opens on it and its actions, the tab's
//! switches from the settings, marked computers contacted only when
//! chosen, their lines, the badges of rows recorded over ssh, folded hits.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use common::*;
use crabitty_plugin_audit_log::clock::{LocalTime, ManualClock};
use crabitty_plugin_audit_log::directory::{self, Directory, header_word};
use crabitty_plugin_audit_log::history::{
    self, Ctx, History, HostState, ScopeView, Tab, line, parse_query,
};
use crabitty_plugin_audit_log::proto::{self, HelloInfo, Reply, Request, WireDetails};
use crabitty_plugin_audit_log::query::{ExitFilter, Row, RowKind, RowParent, RowVia};
use crabitty_plugin_audit_log::record::{Record, body2};
use crabitty_plugin_audit_log::remote::{self, QueryApi, Reach};
use crabitty_plugin_audit_log::scope::{
    self, Choice, LocalSource, Scope, Selector, SourceWord, Switches, Words,
};
use crabitty_plugin_audit_log::service::{Host, Service};
use crabitty_plugin_audit_log::wit::UiEvent;
use crabitty_plugin_rpc::api::WitError;
use crabitty_plugin_rpc::call::Response;
use crabitty_plugin_rpc::capture::{
    CaptureEvent, CommandBegin, CommandEnd, EndState, FullscreenSpan, HostKind, LostOutput,
    OutputCut, OutputData, RunDetails, names as cap,
};
use crabitty_plugin_rpc::hosts::ReachKind;
use crabitty_plugin_rpc::remote::{ChannelEvent, ChannelOpened, ClientRole, names as chn};
use crabitty_plugin_rpc::value::Bytes;
use crabitty_plugin_rpc::value::Value;
use crabitty_plugin_rpc::views::{
    self as vw, BlockDetails, Body, Direction, FieldValue, Hits, Page, Tone, ViewStart, names,
};

const RUN: &str = "00000000000000aa";
const T: u64 = 1_764_300_000_000;

/// [`FakeHost`] as a window of plugin API 1.3: it says who it is, captures
/// output, has no session daemon, opens channels to hosts
/// (which never answer) and remembers the view calls.
struct Win {
    inner: FakeHost,
    /// `channels3.open-host` gives this channel to hosts.
    chan: u64,
    /// Panes of a session window (`sessions.pane-info2` names a session).
    session_panes: Vec<u64>,
    /// The SSH Manager's published host list (`shares.read`; none: not
    /// written yet).
    share: Option<Vec<u8>>,
}

impl Host for Win {
    fn call(&mut self, name: &str, args: &[u8]) -> Result<Vec<u8>, String> {
        match name {
            "shares.read" => {
                self.inner.calls.push((name.to_owned(), args.to_vec()));
                Ok(match &self.share {
                    Some(b) => Ok::<Bytes, WitError>(Bytes(b.clone())).to_bytes(),
                    None => Err::<Bytes, WitError>(WitError::Gone).to_bytes(),
                })
            }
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
                        "The session daemon is not running.".into(),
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
        share: None,
    }
}

/// The SSH Manager's list: `(alias, group, env, tags, marked)`.
fn host_list(hosts: &[(&str, &str, &str, &str, bool)]) -> Vec<u8> {
    let mut s = format!("{} 1\n", header_word());
    for (alias, group, env, tags, marked) in hosts {
        s.push_str(&format!(
            "{alias}\t{group}\t{env}\t{tags}\t{}\t{alias}\t\n",
            u8::from(*marked)
        ));
    }
    s.into_bytes()
}

/// Two groups: acme (web1, web2 marked; web9 not), other (db1 marked,
/// tagged blue as web2 is).
fn acme_list() -> Vec<u8> {
    host_list(&[
        ("web1", "acme", "prod", "", true),
        ("web2", "acme", "", "blue", true),
        ("web9", "acme", "", "", false),
        ("db1", "other", "", "blue", true),
    ])
}

/// The aliases the plugin contacted quietly, in order.
fn contacted(h: &Win) -> Vec<String> {
    h.inner
        .calls
        .iter()
        .filter(|(n, _)| n == "channels4.open-host-quiet")
        .filter_map(|(_, a)| <(String, String, String, u32)>::from_bytes(a).ok())
        .map(|(alias, _, _, _)| alias)
        .collect()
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

/// A search asked again until nothing of this window's log is pending,
/// with its first hit (what is searched, or what a search will read).
fn search_all(svc: &mut Service, h: &mut Win, q: &str) -> Hits {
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

/// [`search_all`] without its first hit (it says what is searched, or on
/// the empty query what a search will read; checked to be there).
fn search(svc: &mut Service, h: &mut Win, q: &str) -> Hits {
    let mut hits = search_all(svc, h, q);
    assert_eq!(
        hits.hits.first().map(|x| x.source.as_str()),
        Some(history::SCOPE),
        "{hits:?}"
    );
    hits.hits.remove(0);
    hits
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
    assert_eq!(
        b.words.sources,
        [
            SourceWord::Here,
            SourceWord::Service,
            SourceWord::Host("proxmox".into())
        ]
    );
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
    assert!(!c.filter.running && c.words.is_empty());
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
    // The form's action opened the tab at a search of that host.
    assert!(opened(&h).contains(&ViewStart::Search("on:proxmox".into())));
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
fn this_computers_rows_show_while_a_host_is_still_connecting() {
    // Broken, the rows of this computer wait for a host that has not
    // answered, the page does not say it is still coming, or the first
    // hit does not count the host (it now says how remote computers
    // stand, where the note used to say "still loading").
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
    let all = search_all(&mut svc, &mut h, "deploy on:local on:proxmox");
    assert!(all.pending, "{all:?}");
    assert_eq!(all.hits.len(), 2, "{all:?}");
    let first = &all.hits[0];
    assert_eq!(first.source, history::SCOPE);
    assert_eq!(first.title, "Searching this computer and proxmox.");
    assert_eq!(
        first.detail.as_deref(),
        Some("Press Enter to change what is searched. 1 computer searched.")
    );
    assert_eq!(all.hits[1].title, "deploy");
    assert_eq!(all.hits[1].source, pane(1));
    // Not marked in the SSH Manager: read for this search only, and how
    // to include it every time.
    assert!(
        all.note
            .as_deref()
            .unwrap()
            .contains(&history::note_one_search("proxmox")),
        "{:?}",
        all.note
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
    // Pane 9 belongs to a session: the session daemon logs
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

// ------------------------------------------------- what is searched

/// The page that says what is searched, its lines' titles in order.
fn scope_lines(svc: &mut Service, h: &mut Win) -> Vec<String> {
    let p = timeline(svc, h, history::SCOPE, None, Direction::Older).unwrap();
    assert_eq!(p.title, history::SCOPE_PAGE_TITLE);
    assert_eq!(p.note.as_deref(), Some(history::PRESS_ENTER));
    p.blocks.into_iter().map(|b| b.command).collect()
}

/// The line of computer `alias` on that page.
fn host_line_of(svc: &mut Service, h: &mut Win, alias: &str) -> String {
    let p = timeline(svc, h, history::SCOPE, None, Direction::Older).unwrap();
    p.blocks
        .into_iter()
        .find(|b| b.id == format!("{}{alias}", line::HOST))
        .map(|b| b.command)
        .unwrap_or_else(|| panic!("no line of {alias}"))
}

/// "Search remote systems" turned on while nothing is chosen and marked
/// computers exist: the page opens again at the line of the choice.
fn remote_on_asks_which(svc: &mut Service, h: &mut Win) {
    act(svc, h, history::SCOPE, line::REMOTE, history::action::ON)
        .unwrap_or_else(|e| panic!("remote on: {e}"));
    assert_eq!(
        opened(h).last(),
        Some(&ViewStart::Timeline(
            history::SCOPE.to_owned(),
            Some(line::CHOICE.to_owned())
        )),
        "turning it on asks which computers"
    );
}

/// An action of a line of that page; the tab opens again at `query`.
fn scope_act(svc: &mut Service, h: &mut Win, block: &str, a: &str, query: &str) {
    act(svc, h, history::SCOPE, block, a).unwrap_or_else(|e| panic!("{block} {a}: {e}"));
    assert_eq!(
        opened(h).last(),
        Some(&ViewStart::Search(query.to_owned())),
        "{block} {a}"
    );
}

/// The fast timer for a while, until `done` or 10 seconds.
fn tick_until(svc: &mut Service, h: &mut Win, mut done: impl FnMut(&Win) -> bool) {
    let until = Instant::now() + Duration::from_secs(10);
    while !done(h) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
        tick(svc, h);
    }
}

#[test]
fn the_new_words_are_read_into_the_scope_and_the_filter() {
    // Broken, a scope word is searched as a free word, `via:` or `group:`
    // does not narrow the rows, a quoted value loses its space, or the
    // words do not resolve to the marked computers they name.
    let local = LocalTime::fixed(0);
    let q = parse_query(
        "make on:group:acme on:tag:\"blue sky\" on:env:prod skip:db1 on:remote on:local via:web1 group:acme",
        T,
        &local,
    );
    assert_eq!(q.filter.words, ["make"]);
    assert_eq!(q.words.sources, [SourceWord::Remote, SourceWord::Local]);
    assert_eq!(
        q.words.selectors,
        [
            Selector::Group("acme".into()),
            Selector::Tag("blue sky".into()),
            Selector::Env("prod".into())
        ]
    );
    assert_eq!(q.words.skip, ["db1"]);
    assert_eq!(q.filter.via.as_deref(), Some("web1"));
    assert_eq!(q.filter.group.as_deref(), Some("acme"));
    // Only scope words: a search of everything there.
    assert!(!parse_query("on:remote", T, &local).is_empty());
    // They reach the scope: the marked computers of the group, one left
    // out by `skip:`.
    let dir = Directory::parse(&acme_list());
    let w = parse_query("make on:group:acme on:remote skip:web2", T, &local).words;
    let s = scope::resolve(
        &w,
        Switches::default(),
        &Choice::Nothing,
        &dir,
        &BTreeMap::new(),
        &BTreeSet::new(),
    );
    assert_eq!(s.remote, ["web1"]);
    assert_eq!(s.left_out, ["web2"]);
    // The empty query names the new words.
    assert!(
        history::NOTE_EMPTY.ends_with("on:group:name, on:remote."),
        "{}",
        history::NOTE_EMPTY
    );
}

fn words_of(q: &str) -> Words {
    parse_query(q, T, &LocalTime::fixed(0)).words
}

fn scope_of(local: &[LocalSource], remote: &[&str]) -> Scope {
    Scope {
        local: local.to_vec(),
        remote: remote.iter().map(|a| (*a).to_owned()).collect(),
        ..Scope::default()
    }
}

fn tab_of(local: bool, remote: bool, choice: Choice) -> Tab {
    Tab {
        switches: Switches { local, remote },
        choice,
        left_out: BTreeSet::new(),
    }
}

#[test]
fn the_first_hit_says_what_is_searched_for_each_switch_and_choice() {
    // Broken, a combination of the two switches and the choice reads as
    // another (this computer said to be searched when it is not, a group
    // or a tag missing, the count wrong or not singular for one), or the
    // remote switch waiting for a choice is not said.
    let both = [LocalSource::Here, LocalSource::Service];
    let five = ["w1", "w2", "w3", "w4", "w5"];
    let none = words_of("make");
    let acme = Choice::Group("acme".into());
    let cases: Vec<(Words, Tab, Scope, &str)> = vec![
        (
            none.clone(),
            tab_of(true, false, Choice::Nothing),
            scope_of(&both, &[]),
            "Searching this computer.",
        ),
        (
            none.clone(),
            tab_of(true, true, Choice::Nothing),
            scope_of(&both, &[]),
            "Searching this computer. Remote systems are on, but no computers are chosen yet.",
        ),
        (
            none.clone(),
            tab_of(true, true, acme.clone()),
            scope_of(&both, &five),
            "Searching this computer and 5 marked computers in acme.",
        ),
        (
            none.clone(),
            tab_of(false, true, acme.clone()),
            scope_of(&[], &five),
            "Searching 5 marked computers in acme only.",
        ),
        (
            none.clone(),
            tab_of(true, true, Choice::Tag("blue".into())),
            scope_of(&both, &["w1"]),
            "Searching this computer and 1 marked computer tagged blue.",
        ),
        (
            none.clone(),
            tab_of(
                true,
                true,
                Choice::Hosts(["w1", "w2", "w3"].map(String::from).into()),
            ),
            scope_of(&both, &["w1", "w2", "w3"]),
            "Searching this computer and 3 marked computers.",
        ),
        (
            none.clone(),
            tab_of(false, true, Choice::Hosts(["w1"].map(String::from).into())),
            scope_of(&[], &["w1"]),
            "Searching w1 only.",
        ),
        (
            none.clone(),
            tab_of(false, true, Choice::Nothing),
            scope_of(&[], &[]),
            history::NOTHING_NO_CHOICE,
        ),
        (
            none.clone(),
            tab_of(false, false, acme.clone()),
            scope_of(&[], &[]),
            history::NOTHING_SEARCHED,
        ),
        // Source words override the switches.
        (
            words_of("make on:here"),
            tab_of(true, true, Choice::Nothing),
            scope_of(&[LocalSource::Here], &[]),
            "Searching this window's log.",
        ),
        (
            words_of("make on:service on:web1 on:web2"),
            tab_of(true, false, Choice::Nothing),
            scope_of(&[LocalSource::Service], &["web1", "web2"]),
            "Searching the session daemon's log and 2 computers.",
        ),
        (
            words_of("make on:group:acme"),
            tab_of(true, true, Choice::Nothing),
            scope_of(&both, &["w1", "w2"]),
            "Searching this computer and 2 marked computers in acme.",
        ),
    ];
    for (words, tab, scope, want) in cases {
        assert_eq!(
            history::scope_title(&words, &tab, &scope),
            want,
            "{tab:?} {scope:?}"
        );
    }
    // The hit: its detail, the summary after it, the warning tone while a
    // choice is wanted, no block (Enter opens the page).
    let tab = tab_of(true, true, acme);
    let h = history::scope_hit(
        &none,
        &tab,
        &scope_of(&both, &["w1", "w2"]),
        Some("2 computers searched, 1 offline."),
    );
    assert_eq!(h.source, history::SCOPE);
    // It names the first line of its page: the page opens there, with the
    // switches selected, not at its last computer.
    assert_eq!(h.block.as_deref(), Some(history::line::LOCAL));
    assert_eq!(
        h.detail.as_deref(),
        Some("Press Enter to change what is searched. 2 computers searched, 1 offline.")
    );
    assert_eq!(h.tone, Tone::Normal);
    let waiting = history::scope_hit(
        &none,
        &tab_of(true, true, Choice::Nothing),
        &scope_of(&both, &[]),
        None,
    );
    assert_eq!(waiting.detail.as_deref(), Some(history::SCOPE_DETAIL));
    assert_eq!(waiting.tone, Tone::Warning);
}

#[test]
fn the_remote_switch_with_no_marked_computer_goes_back_to_the_search() {
    // Broken, turning the switch on where no computer is marked opens a
    // page with nothing to choose from, instead of the search again.
    let dir = temp_dir("hist-scope-no-marked");
    let mut h = win();
    let mut svc = service(&dir, &mut h);
    command(&mut svc, &mut h, 1, 1, "make", b"ok\n", T);
    let _ = search_all(&mut svc, &mut h, "make");
    scope_act(&mut svc, &mut h, line::REMOTE, history::action::ON, "make");
}

#[test]
fn nothing_chosen_contacts_no_computer_and_a_group_only_its_marked_ones() {
    // Broken, the remote switch with nothing chosen contacts a computer,
    // a group's choice reaches a computer of another group or one not
    // marked, or Enter on the first hit does not open the page with the
    // switches, the choice, the groups, the tags and each computer.
    let dir = temp_dir("hist-scope-group");
    let mut h = win();
    h.share = Some(acme_list());
    let mut svc = service(&dir, &mut h);
    command(&mut svc, &mut h, 1, 1, "make", b"ok\n", T);
    let all = search_all(&mut svc, &mut h, "make");
    assert_eq!(all.hits[0].title, "Searching this computer.");
    assert_eq!(all.hits[1].title, "make");
    // Remote systems on, nothing chosen yet: the person is asked which.
    remote_on_asks_which(&mut svc, &mut h);
    let all = search_all(&mut svc, &mut h, "make");
    assert_eq!(
        all.hits[0].title,
        format!("Searching this computer. {}", history::NO_CHOICE_YET)
    );
    assert!(
        all.note.as_deref().unwrap().contains(scope::NOTE_CHOOSE),
        "{:?}",
        all.note
    );
    // Absence is shown by waiting past the time a scope rests before
    // computers are contacted, then asking the timer again.
    std::thread::sleep(Duration::from_millis(remote::REST_MS + 200));
    tick(&mut svc, &mut h);
    let _ = search_all(&mut svc, &mut h, "make");
    tick(&mut svc, &mut h);
    assert!(contacted(&h).is_empty(), "{:?}", contacted(&h));
    // The page Enter opens on the first hit.
    let lines = scope_lines(&mut svc, &mut h);
    assert_eq!(
        lines,
        [
            "Search this computer: On",
            "Search remote systems: On",
            "Marked computers to search: none chosen",
            "acme: 2 marked computers",
            "other: 1 marked computer",
            "blue: 2 marked computers",
            "[ ] web1 \u{b7} acme \u{b7} prod: not in this search",
            "[ ] web2 \u{b7} acme: not in this search",
            "[ ] db1 \u{b7} other: not in this search",
        ]
    );
    // The group acme: its two marked computers, after the scope rested.
    scope_act(
        &mut svc,
        &mut h,
        &format!("{}acme", line::GROUP),
        history::action::SEARCH_THESE,
        "make",
    );
    let all = search_all(&mut svc, &mut h, "make");
    assert_eq!(
        all.hits[0].title,
        "Searching this computer and 2 marked computers in acme."
    );
    assert!(
        all.hits[0]
            .detail
            .as_deref()
            .unwrap()
            .ends_with("2 computers searched."),
        "{:?}",
        all.hits[0]
    );
    // This computer's row is there while they are contacted.
    assert_eq!(all.hits[1].title, "make");
    assert!(all.pending);
    tick_until(&mut svc, &mut h, |h| contacted(h).len() >= 2);
    let mut c = contacted(&h);
    c.sort();
    assert_eq!(c, ["web1", "web2"]);
    // The connection that may ask for a password was not used for them.
    let interactive: Vec<Option<String>> = h
        .inner
        .calls
        .iter()
        .filter(|(n, _)| n == cap::OPEN_HOST)
        .filter_map(|(_, a)| <(Option<String>, String, String)>::from_bytes(a).ok())
        .map(|(alias, _, _)| alias)
        .filter(Option::is_some)
        .collect();
    assert!(interactive.is_empty(), "{interactive:?}");
    let lines = scope_lines(&mut svc, &mut h);
    assert_eq!(lines[2], "Marked computers to search: group acme");
    assert!(lines.contains(&"[x] web1 \u{b7} acme \u{b7} prod: Connecting\u{2026}".to_owned()));
    assert!(lines.contains(&"[x] web2 \u{b7} acme: Connecting\u{2026}".to_owned()));
    assert!(lines.contains(&"[ ] db1 \u{b7} other: not in this search".to_owned()));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn each_line_of_the_page_changes_the_tab_and_opens_the_same_search_again() {
    // Broken, an action changes nothing, changes the wrong thing, opens
    // another search than the one typed, or the tab's state outlives the
    // tab.
    let dir = temp_dir("hist-scope-acts");
    let mut h = win();
    h.share = Some(acme_list());
    let mut svc = service(&dir, &mut h);
    command(&mut svc, &mut h, 1, 1, "make", b"ok\n", T);
    let q = "make exit:ok";
    let title = |svc: &mut Service, h: &mut Win| search_all(svc, h, q).hits[0].title.clone();
    assert_eq!(title(&mut svc, &mut h), "Searching this computer.");
    // The switches: their details offer the one action they can take.
    let d = details(&mut svc, &mut h, history::SCOPE, line::LOCAL).unwrap();
    assert_eq!(d.title, "Search this computer");
    assert_eq!(
        d.actions,
        [(history::action::OFF.to_owned(), "Turn off".to_owned())]
    );
    scope_act(&mut svc, &mut h, line::LOCAL, history::action::OFF, q);
    let all = search_all(&mut svc, &mut h, q);
    assert_eq!(all.hits.len(), 1, "nothing of this computer: {all:?}");
    assert_eq!(all.hits[0].title, history::NOTHING_SEARCHED);
    assert_eq!(
        scope_lines(&mut svc, &mut h)[0],
        "Search this computer: Off"
    );
    scope_act(&mut svc, &mut h, line::LOCAL, history::action::ON, q);
    // A group: its details list its marked computers.
    let other = format!("{}other", line::GROUP);
    let d = details(&mut svc, &mut h, history::SCOPE, &other).unwrap();
    assert_eq!(d.fields[0].1, FieldValue::Text("db1".into()));
    assert_eq!(d.actions[0].1, "Search these computers");
    scope_act(&mut svc, &mut h, &other, history::action::SEARCH_THESE, q);
    assert_eq!(
        title(&mut svc, &mut h),
        "Searching this computer and 1 marked computer in other."
    );
    assert!(
        host_line_of(&mut svc, &mut h, "db1").starts_with("[x] db1 \u{b7} other: "),
        "{}",
        host_line_of(&mut svc, &mut h, "db1")
    );
    // Left out, then included again.
    let db1 = format!("{}db1", line::HOST);
    scope_act(&mut svc, &mut h, &db1, history::action::LEAVE, q);
    assert_eq!(
        host_line_of(&mut svc, &mut h, "db1"),
        "[ ] db1 \u{b7} other: left out"
    );
    assert_eq!(title(&mut svc, &mut h), "Searching this computer.");
    let d = details(&mut svc, &mut h, history::SCOPE, &db1).unwrap();
    assert_eq!(d.actions[0].1, "Include in this search");
    scope_act(&mut svc, &mut h, &db1, history::action::INCLUDE, q);
    assert!(host_line_of(&mut svc, &mut h, "db1").starts_with("[x] db1"));
    // A computer outside the choice: the choice becomes the computers
    // ticked.
    let web1 = format!("{}web1", line::HOST);
    scope_act(&mut svc, &mut h, &web1, history::action::INCLUDE, q);
    assert_eq!(
        scope_lines(&mut svc, &mut h)[2],
        "Marked computers to search: 2 chosen"
    );
    assert_eq!(
        title(&mut svc, &mut h),
        "Searching this computer and 2 marked computers."
    );
    // Only one computer: this computer off, that one alone.
    let web2 = format!("{}web2", line::HOST);
    scope_act(&mut svc, &mut h, &web2, history::action::ONLY, q);
    assert_eq!(title(&mut svc, &mut h), "Searching web2 only.");
    let lines = scope_lines(&mut svc, &mut h);
    assert_eq!(lines[0], "Search this computer: Off");
    assert_eq!(lines[2], "Marked computers to search: 1 chosen");
    // A tag.
    scope_act(
        &mut svc,
        &mut h,
        &format!("{}blue", line::TAG),
        history::action::SEARCH_THESE,
        q,
    );
    assert_eq!(
        title(&mut svc, &mut h),
        "Searching 2 marked computers tagged blue only."
    );
    // Remote systems off as well: nothing.
    scope_act(&mut svc, &mut h, line::REMOTE, history::action::OFF, q);
    assert_eq!(title(&mut svc, &mut h), history::NOTHING_SEARCHED);
    // What cannot be done is refused with a sentence.
    assert_eq!(
        act(
            &mut svc,
            &mut h,
            history::SCOPE,
            &format!("{}nogroup", line::GROUP),
            history::action::SEARCH_THESE
        ),
        Err(scope::note_no_group("nogroup"))
    );
    assert!(act(&mut svc, &mut h, history::SCOPE, line::LOCAL, "nonsense").is_err());
    assert!(
        act(
            &mut svc,
            &mut h,
            history::SCOPE,
            "h:-bad",
            history::action::LEAVE
        )
        .is_err()
    );
    // Closing the tab forgets it: the settings' defaults again.
    let _ = svc.handle(
        &mut h,
        names::ON_VIEW_CLOSED,
        &(history::VIEW.to_owned(),).to_bytes(),
    );
    assert_eq!(title(&mut svc, &mut h), "Searching this computer.");
    assert_eq!(
        scope_lines(&mut svc, &mut h)[..3],
        [
            "Search this computer: On",
            "Search remote systems: Off",
            "Marked computers to search: none chosen"
        ]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn with_no_marked_computer_the_page_says_how_to_mark_one() {
    // Broken, the page lists nothing and says nothing when no computer is
    // marked, or hides that the SSH Manager is off.
    let dir = temp_dir("hist-scope-none");
    let mut h = win();
    h.share = Some(host_list(&[("web9", "acme", "", "", false)]));
    let mut svc = service(&dir, &mut h);
    let _ = search_all(&mut svc, &mut h, "make");
    let lines = scope_lines(&mut svc, &mut h);
    assert_eq!(lines[3], scope::NOTE_NO_MARKED);
    assert_eq!(lines.len(), 4, "{lines:?}");
    // The SSH Manager off: its sentence instead.
    let view = ScopeView {
        dir: Directory::with_note(directory::NOTE_MANAGER_OFF),
        ..ScopeView::default()
    };
    let b = view.blocks();
    assert_eq!(b[3].command, directory::NOTE_MANAGER_OFF);
    assert_eq!(b[3].tone, Tone::Warning);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_computers_line_for_every_state() {
    // Broken, a state reads as another, a computer that could not be read
    // shows a ticked box, or a kind's sentence is not the one of the
    // remote side.
    let line = |state: HostState| history::host_line("web3", Some("acme"), Some("prod"), &state);
    assert_eq!(
        line(HostState::In(Reach::Ready(12))),
        "[x] web3 \u{b7} acme \u{b7} prod: 12 results"
    );
    assert_eq!(
        line(HostState::In(Reach::Ready(1))),
        "[x] web3 \u{b7} acme \u{b7} prod: 1 result"
    );
    assert_eq!(
        line(HostState::In(Reach::Waiting)),
        "[x] web3 \u{b7} acme \u{b7} prod: not read yet"
    );
    assert_eq!(
        line(HostState::In(Reach::Connecting)),
        "[x] web3 \u{b7} acme \u{b7} prod: Connecting\u{2026}"
    );
    assert_eq!(
        line(HostState::In(Reach::KeyChanged(
            3,
            "The audit key of web3 has changed.".into()
        ))),
        "[x] web3 \u{b7} acme \u{b7} prod: 3 results. The audit key of web3 has changed."
    );
    assert_eq!(
        line(HostState::LeftOut),
        "[ ] web3 \u{b7} acme \u{b7} prod: left out"
    );
    assert_eq!(
        line(HostState::NotChosen),
        "[ ] web3 \u{b7} acme \u{b7} prod: not in this search"
    );
    for kind in [
        ReachKind::Offline,
        ReachKind::NeedsSignIn,
        ReachKind::HostKeyUnknown,
        ReachKind::HostKeyChanged,
        ReachKind::NoProgram,
        ReachKind::TooOld,
        ReachKind::NoPlugin,
        ReachKind::Refused,
        ReachKind::Other,
    ] {
        let s = remote::reach_sentence(kind, "web3", 8_000);
        assert_eq!(
            line(HostState::In(Reach::Failed(kind, s.clone()))),
            format!("web3 \u{b7} acme \u{b7} prod: {s}"),
            "{kind:?}"
        );
    }
    assert_eq!(
        history::host_line(
            "web3",
            None,
            None,
            &HostState::In(Reach::Failed(
                ReachKind::Offline,
                remote::reach_sentence(ReachKind::Offline, "web3", 8_000)
            ))
        ),
        "web3: Offline: web3 did not answer within 8 seconds."
    );
    // Without a group, no separator; a name with control characters is
    // cleaned.
    assert_eq!(
        history::host_line("db1", None, None, &HostState::LeftOut),
        "[ ] db1: left out"
    );
    assert_eq!(
        history::host_line("db1", Some("ac\u{1b}me"), None, &HostState::NotChosen),
        "[ ] db1 \u{b7} acme: not in this search"
    );
}

#[test]
fn the_windows_sentence_takes_the_place_of_sign_in() {
    // Broken, Windows offers a sign-in it cannot do, or another system
    // loses it; or a computer gets an action that does not fit its state.
    let needs = |kind| HostState::In(Reach::Failed(kind, remote::reach_sentence(kind, "web1", 0)));
    let ids =
        |d: &BlockDetails| -> Vec<String> { d.actions.iter().map(|(i, _)| i.clone()).collect() };
    for kind in [ReachKind::NeedsSignIn, ReachKind::HostKeyUnknown] {
        let other = history::marked_details("web1", None, &needs(kind), false);
        assert_eq!(
            ids(&other),
            ["leave", "only", "retry", "signin"],
            "{kind:?}"
        );
        assert_eq!(other.actions[3].1, "Sign in to web1\u{2026}");
        assert!(!other.fields.iter().any(|(l, _)| l == "Sign in"));
        let windows = history::marked_details("web1", None, &needs(kind), true);
        assert_eq!(ids(&windows), ["leave", "only", "retry"], "{kind:?}");
        assert!(
            windows
                .fields
                .iter()
                .any(|(_, v)| *v == FieldValue::Text(remote::WINDOWS_KEY_ONLY.into())),
            "{windows:?}"
        );
    }
    // Offline: try again, never a sign-in.
    let off = history::marked_details("web1", None, &needs(ReachKind::Offline), false);
    assert_eq!(ids(&off), ["leave", "only", "retry"]);
    // A changed key: accept it.
    let key = history::marked_details(
        "web1",
        None,
        &HostState::In(Reach::KeyChanged(0, "changed".into())),
        false,
    );
    assert_eq!(ids(&key), ["leave", "only", "accept"]);
    // Left out or not chosen: include.
    for s in [HostState::LeftOut, HostState::NotChosen] {
        let d = history::marked_details("web1", None, &s, false);
        assert_eq!(ids(&d), ["include", "only"]);
        assert_eq!(d.actions[0].1, "Include in this search");
    }
    let ready = history::marked_details("web1", None, &HostState::In(Reach::Ready(2)), false);
    assert_eq!(ready.actions[0].1, "Leave out of this search");
    assert_eq!(ready.actions[1].1, "Search only this computer");
    assert_eq!(ready.fields[0].1, FieldValue::Text("2 results".into()));
}

/// A host whose `settings.get-all` gives `pairs`.
struct Settings(Vec<(String, String)>);

impl Host for Settings {
    fn call(&mut self, name: &str, _args: &[u8]) -> Result<Vec<u8>, String> {
        Ok(match name {
            "settings.get-all" => {
                let mut w = vec![0u8];
                crabitty_plugin_audit_log::wit::encode_key_values(&self.0, &mut w);
                w
            }
            _ => Ok::<(), WitError>(()).to_bytes(),
        })
    }
}

#[test]
fn the_tabs_switches_start_from_the_settings_and_go_with_the_tab() {
    // Broken, the two settings do not set the switches of a new tab, or a
    // closed tab's switches and choice come back.
    let mut hist = History::default();
    assert!(hist.tab().is_none());
    let mut host = Settings(vec![
        ("history_search_local".into(), "false".into()),
        ("history_search_remote".into(), "true".into()),
    ]);
    let tab = hist.tab_mut(&mut host);
    assert_eq!(
        tab.switches,
        Switches {
            local: false,
            remote: true
        }
    );
    tab.choice = Choice::Group("acme".into());
    // Made once: the settings are not read again while the tab lives.
    host.0.clear();
    assert_eq!(hist.tab_mut(&mut host).choice, Choice::Group("acme".into()));
    hist.closed();
    assert!(hist.tab().is_none());
    // No settings: this computer on, remote systems off.
    assert_eq!(hist.tab_mut(&mut host).switches, Switches::default());
    assert_eq!(hist.tab().unwrap().choice, Choice::Nothing);
}

fn row(id: &str, at: u64, command: &str, host: Option<&str>, via: Option<&str>) -> Row {
    Row {
        id: id.into(),
        kind: RowKind::Command,
        at,
        ended: Some(at + 1),
        exit: Some(0),
        run: String::new(),
        pane: 1,
        cmd: 1,
        state: None,
        command: Some(command.into()),
        cwd: Some("/srv".into()),
        host: host.map(str::to_owned),
        user: None,
        session_name: None,
        window_title: None,
        tab_title: None,
        elevated: None,
        elevated_by: None,
        out: None,
        text: None,
        excerpt: None,
        parent: None,
        via: via.map(|a| RowVia {
            alias: a.into(),
            target: None,
            group: None,
        }),
    }
}

#[test]
fn badges_say_where_a_row_came_from() {
    // Broken, a row this terminal recorded over ssh does not say so, a
    // host's own row does not name the host, a folded hit lacks one of its
    // two badges, or the row's own badges push them out.
    let ssh = row("local|log2|0|1", T, "make", Some("web1"), Some("web1"));
    let plain = row("local|log2|0|2", T, "ls", Some("box1"), None);
    let b = |log: &str, r: &Row, folded: bool| history::row_hit(log, r, folded).badges;
    assert_eq!(b(remote::LOCAL, &ssh, false), ["web1 via ssh"]);
    assert!(b(remote::LOCAL, &plain, false).is_empty());
    assert_eq!(
        b(remote::SERVICE, &ssh, false),
        ["session daemon", "web1 via ssh"]
    );
    let theirs = row("local|log2|0|7", T, "make", Some("web1"), None);
    assert_eq!(b("host:web1", &theirs, false), ["web1"]);
    assert_eq!(b("host:web1", &theirs, true), ["web1 via ssh", "web1"]);
    // The row's own badges follow, at most four in all.
    let mut busy = ssh.clone();
    busy.kind = RowKind::Running;
    busy.elevated = Some("root".into());
    busy.state = Some("interrupted".into());
    let all = b(remote::SERVICE, &busy, false);
    assert_eq!(all, ["session daemon", "web1 via ssh", "running", "root"]);
    // The badge's one wording.
    assert_eq!(
        crabitty_plugin_audit_log::pager::via_badge("web1"),
        "web1 via ssh"
    );
}

// A window driven by hand: channels to the session daemon and to hosts,
// what was sent on each, the host list.
#[derive(Default)]
struct Net {
    next: u64,
    chans: BTreeMap<u64, Option<String>>,
    sent: Vec<(u64, Vec<u8>)>,
    quiet: Vec<String>,
    share: Vec<u8>,
}

impl Net {
    fn chan_of(&self, alias: Option<&str>) -> u64 {
        *self
            .chans
            .iter()
            .find(|(_, h)| h.as_deref() == alias)
            .map(|(c, _)| c)
            .unwrap_or_else(|| panic!("no channel to {alias:?}"))
    }

    fn requests(&self, chan: u64) -> Vec<(u32, Request)> {
        self.sent
            .iter()
            .filter(|(c, _)| *c == chan)
            .filter_map(|(_, b)| proto::decode_request(b).ok())
            .collect()
    }
}

impl Host for Net {
    fn call(&mut self, name: &str, args: &[u8]) -> Result<Vec<u8>, String> {
        let ok = || Ok::<(), WitError>(()).to_bytes();
        Ok(match name {
            "channels4.open-host-quiet" => {
                let (h, _, _, _) = <(String, String, String, u32)>::from_bytes(args).unwrap();
                self.next += 1;
                self.quiet.push(h.clone());
                self.chans.insert(self.next, Some(h));
                Ok::<u64, WitError>(self.next).to_bytes()
            }
            "channels3.open-host" => {
                let (h, _, _) = <(Option<String>, String, String)>::from_bytes(args).unwrap();
                self.next += 1;
                self.chans.insert(self.next, h);
                Ok::<u64, WitError>(self.next).to_bytes()
            }
            n if n == chn::CHANNELS_SEND => {
                let (c, Bytes(b)) = <(u64, Bytes)>::from_bytes(args).unwrap();
                self.sent.push((c, b));
                ok()
            }
            "shares.read" => Ok::<Bytes, WitError>(Bytes(self.share.clone())).to_bytes(),
            _ => ok(),
        })
    }
}

fn greet(api: &mut QueryApi, n: &mut Net, chan: u64, machine: &str, can: &[&str]) {
    api.on_channel(
        n,
        &ChannelEvent::Opened(ChannelOpened {
            chan,
            client: 0,
            role: ClientRole::ReadWrite,
            name: "audit".into(),
        }),
    );
    let hello = proto::encode_reply(
        0,
        &Reply::Hello(HelloInfo {
            proto: 1,
            plugin_version: "0.3.0".into(),
            machine: Some(machine.into()),
            user: None,
            chains: vec!["log2".into()],
            public_key: None,
            anchor: None,
            can: can.iter().map(|s| (*s).to_owned()).collect(),
        }),
    );
    api.on_channel(n, &ChannelEvent::Data(chan, hello));
}

/// Answers every request of `chan` not answered yet: searches with `rows`,
/// details with `details`.
fn answer(
    api: &mut QueryApi,
    n: &mut Net,
    chan: u64,
    done: &mut BTreeSet<(u64, u32)>,
    rows: &[Row],
    details: Option<&WireDetails>,
) {
    for (rid, req) in n.requests(chan) {
        if !done.insert((chan, rid)) {
            continue;
        }
        let hits = || crabitty_plugin_audit_log::query::Hits {
            rows: rows.to_vec(),
            next: None,
            done: true,
            note: None,
        };
        let (req, parents) = match req {
            Request::Parents(inner) => (*inner, true),
            other => (other, false),
        };
        let reply = match req {
            Request::Search { .. } => Reply::Hits(hits()),
            Request::SearchIn { .. } => Reply::HitsVia(hits()),
            Request::Details(_) => match details {
                Some(d) => Reply::Details(Box::new(d.clone())),
                None => continue,
            },
            Request::DetailsVia(_) => match details {
                Some(d) => Reply::DetailsVia(Box::new(d.clone())),
                None => continue,
            },
            _ => continue,
        };
        let reply = if parents {
            Reply::Parents(Box::new(reply))
        } else {
            reply
        };
        api.on_channel(
            n,
            &ChannelEvent::Data(chan, proto::encode_reply(rid, &reply)),
        );
    }
}

#[test]
fn an_entry_read_from_the_daemon_shows_its_badge_and_its_details_say_ran_inside() {
    // Broken, a command typed in a remote shell after `ssh` and read from
    // this computer's session daemon shows in the History tab as if typed
    // at the local prompt: no "inside" badge, and no "Ran inside" in its
    // details (the parent lost on the wire, or not asked for).
    let dir = temp_dir("hist-parent-wire");
    let mut api = QueryApi::new(&dir);
    api.set_clock(Box::new(ManualClock::new(T0)));
    api.set_rest_ms(0);
    let mut n = Net::default();
    let mut hist = History::default();
    let local = LocalTime::fixed(0);
    let running = |_: &str,
                   _: u64,
                   _: u64|
     -> Option<Vec<crabitty_plugin_audit_log::query::OutEvent>> { None };
    let ctx = Ctx {
        now_ms: T,
        local: &local,
        running: &running,
    };
    let q = "uname on:service";
    let (first, _) = hist.search(&mut api, &mut n, q, None, 50, &ctx);
    assert!(first.unwrap().pending);
    let svc = n.chan_of(None);
    greet(
        &mut api,
        &mut n,
        svc,
        "box1",
        &[
            proto::can::SEARCH_IN,
            proto::can::DETAILS_VIA,
            proto::can::TIMELINE_VIA,
            proto::can::PARENTS,
        ],
    );
    assert!(
        matches!(
            n.requests(svc).last(),
            Some((_, Request::Parents(inner))) if matches!(**inner, Request::SearchIn { .. })
        ),
        "{:?}",
        n.requests(svc)
    );
    let t = 1_000_000;
    let mut entry = row("local|log2|0|3", t, "uname", Some("box2"), None);
    entry.run = "00000000000000aa".into();
    entry.cmd = 2;
    entry.parent = Some(RowParent {
        cmd: 1,
        command: Some("ssh box2".into()),
    });
    let mut done = BTreeSet::new();
    answer(&mut api, &mut n, svc, &mut done, &[entry.clone()], None);
    let (hits, _) = hist.search(&mut api, &mut n, q, None, 50, &ctx);
    let hits = hits.unwrap();
    assert!(!hits.pending, "{hits:?}");
    let hit = hits
        .hits
        .iter()
        .find(|h| h.block.as_deref() == Some("local|log2|0|3"))
        .unwrap_or_else(|| panic!("{hits:?}"));
    assert!(hit.badges.iter().any(|b| b == "inside ssh box2"), "{hit:?}");
    // Its details, asked with parents too, say the command it ran inside.
    let (d, _) = hist.details(&mut api, &mut n, &hit.source, "local|log2|0|3");
    assert_eq!(d, Err(history::DETAILS_LOADING.to_owned()));
    assert!(
        matches!(
            n.requests(svc).last(),
            Some((_, Request::Parents(inner))) if matches!(**inner, Request::DetailsVia(_))
        ),
        "{:?}",
        n.requests(svc)
    );
    let begin = body2::Begin {
        run: "00000000000000aa".into(),
        pane: 1,
        tab: 1,
        window: 1,
        cmd: 2,
        command: Some("uname".into()),
        host: Some("box2".into()),
        started: t,
        ..Default::default()
    };
    let end = body2::End {
        state: "finished".into(),
        exit: Some(0),
        finished: t + 1,
        duration_ms: Some(1),
        ..Default::default()
    };
    let rec = Record::new(
        9,
        t + 1,
        [0; 32],
        &body2::command(&begin, &end, &body2::OutRef::off()),
    );
    let wire = WireDetails {
        id: "local|log2|0|3".into(),
        seq: 9,
        lines: vec![rec.to_line()],
        state: crabitty_plugin_audit_log::query::ProofState::NotSignedYet,
        remote: None,
        parent: entry.parent.clone(),
    };
    answer(&mut api, &mut n, svc, &mut done, &[], Some(&wire));
    let (d, _) = hist.details(&mut api, &mut n, &hit.source, "local|log2|0|3");
    let d = d.unwrap();
    assert!(
        d.fields.contains(&(
            history::RAN_INSIDE.to_owned(),
            FieldValue::Text("ssh box2".to_owned())
        )),
        "{:?}",
        d.fields
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_folded_hit_carries_both_badges_and_its_details_say_so() {
    // Broken, the same command shows twice (once from this computer, once
    // from the host), the hit kept lacks a badge, or its details do not
    // say it was also recorded on this computer.
    let dir = temp_dir("hist-fold");
    let mut api = QueryApi::new(&dir);
    api.set_clock(Box::new(ManualClock::new(T0)));
    api.set_rest_ms(0);
    let mut n = Net {
        share: host_list(&[("web1", "acme", "", "", true)]),
        ..Net::default()
    };
    let mut hist = History::default();
    let local = LocalTime::fixed(0);
    let running = |_: &str,
                   _: u64,
                   _: u64|
     -> Option<Vec<crabitty_plugin_audit_log::query::OutEvent>> { None };
    let ctx = Ctx {
        now_ms: T,
        local: &local,
        running: &running,
    };
    let q = "make on:service on:web1";
    let (first, _) = hist.search(&mut api, &mut n, q, None, 50, &ctx);
    assert!(first.unwrap().pending);
    assert_eq!(n.quiet, ["web1"], "contacted quietly");
    let svc = n.chan_of(None);
    let web1 = n.chan_of(Some("web1"));
    greet(&mut api, &mut n, svc, "box1", &[proto::can::SEARCH_IN]);
    greet(&mut api, &mut n, web1, "web1", &[]);
    let t = 1_000_000;
    let mut done = BTreeSet::new();
    answer(
        &mut api,
        &mut n,
        svc,
        &mut done,
        &[row("local|log2|0|1", t, "make", Some("web1"), Some("web1"))],
        None,
    );
    answer(
        &mut api,
        &mut n,
        web1,
        &mut done,
        &[row("local|log2|0|7", t + 1_500, "make", Some("web1"), None)],
        None,
    );
    let (hits, _) = hist.search(&mut api, &mut n, q, None, 50, &ctx);
    let hits = hits.unwrap();
    assert!(!hits.pending, "{hits:?}");
    assert_eq!(hits.hits.len(), 2, "one hit for the command: {hits:?}");
    assert_eq!(hits.hits[0].source, history::SCOPE);
    assert_eq!(
        hits.hits[0].title,
        "Searching the session daemon's log and web1."
    );
    let hit = &hits.hits[1];
    assert_eq!(hit.source, history::pane_id("host:web1", "", 1));
    assert_eq!(hit.badges, ["web1 via ssh", "web1"]);
    // Marked: no sentence about reading it for one search only.
    assert!(
        !hits
            .note
            .as_deref()
            .unwrap_or("")
            .contains(history::NOTE_EVERY_TIME),
        "{:?}",
        hits.note
    );
    // Its details: the host's record, and that this computer has it too.
    let block = hit.block.clone().unwrap();
    let (d, _) = hist.details(&mut api, &mut n, &hit.source, &block);
    assert_eq!(d, Err(history::DETAILS_LOADING.to_owned()));
    let begin = body2::Begin {
        run: "00000000000000aa".into(),
        pane: 1,
        tab: 1,
        window: 1,
        cmd: 1,
        command: Some("make".into()),
        cwd: Some("/srv".into()),
        host: Some("web1".into()),
        started: t + 1_500,
        ..Default::default()
    };
    let end = body2::End {
        state: "finished".into(),
        exit: Some(0),
        finished: t + 1_501,
        duration_ms: Some(1),
        ..Default::default()
    };
    let rec = Record::new(
        9,
        t + 1_501,
        [0; 32],
        &body2::command(&begin, &end, &body2::OutRef::off()),
    );
    let wire = WireDetails {
        id: block.clone(),
        seq: 9,
        lines: vec![rec.to_line()],
        state: crabitty_plugin_audit_log::query::ProofState::NotSignedYet,
        remote: None,
        parent: None,
    };
    answer(&mut api, &mut n, web1, &mut done, &[], Some(&wire));
    let (d, _) = hist.details(&mut api, &mut n, &hit.source, &block);
    let d = d.unwrap();
    assert_eq!(d.title, "make");
    assert!(
        d.fields.contains(&(
            "Note".to_owned(),
            FieldValue::Text(remote::NOTE_ALSO_HERE.to_owned())
        )),
        "{:?}",
        d.fields
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_daemons_record_in_the_list_shows_what_this_terminal_knew() {
    // Broken, Details of a daemon's record opened in the record list leaves
    // out what this terminal knew of its ssh connection, or shows the facts
    // of another command.
    let via = body2::Via::new(
        "web1",
        None,
        Some("alice@web1.example:22"),
        None,
        Some("acme"),
        body2::MARKS_INJECTED,
        crabitty_plugin_audit_log::describe::SSH_MANAGER,
    )
    .unwrap();
    let begin = body2::Begin {
        run: "00000000000000aa".into(),
        pane: 3,
        tab: 1,
        window: 1,
        cmd: 4,
        command: Some("uptime".into()),
        cwd: Some("/home/alice".into()),
        host: Some("web1".into()),
        started: T,
        ..Default::default()
    };
    let end = body2::End {
        state: "finished".into(),
        exit: Some(0),
        finished: T + 5,
        duration_ms: Some(5),
        ..Default::default()
    };
    let cmd = Record::new(
        12,
        T + 5,
        [0; 32],
        &body2::command(&begin, &end, &body2::OutRef::off()),
    );
    let fact = |b: &body2::Begin| {
        Record::new(
            11,
            T,
            [0; 32],
            &body2::remote(&body2::Remote::after_begin(b, &via, None)),
        )
        .to_line()
    };
    let wire = |remote: Option<String>| WireDetails {
        id: "local|log2|0|12".into(),
        seq: 12,
        lines: vec![cmd.to_line()],
        state: crabitty_plugin_audit_log::query::ProofState::NotSignedYet,
        remote,
        parent: None,
    };
    let local = LocalTime::fixed(0);
    let text = |w: &WireDetails| {
        crabitty_plugin_audit_log::service::service_details_text(w, "Verified.", &local, T)
    };
    let known = crabitty_plugin_audit_log::describe::KNOWN_LABEL;
    let with = text(&wire(Some(fact(&begin))));
    assert!(
        with.contains(&format!("{known}: Connected with ssh to web1")),
        "{with}"
    );
    assert!(
        with.contains(crabitty_plugin_audit_log::describe::REPORTED_LABEL),
        "{with}"
    );
    // The facts of another command of the pane: not shown.
    let other = body2::Begin {
        cmd: 5,
        ..begin.clone()
    };
    assert!(!text(&wire(Some(fact(&other)))).contains(known));
    // None, or a line that is not a `remote` record: not shown.
    assert!(!text(&wire(None)).contains(known));
    assert!(!text(&wire(Some(cmd.to_line()))).contains(known));
}

#[test]
fn the_empty_query_starts_with_what_a_search_will_read_and_contacts_nothing() {
    // Broken, the tab opens with no way to choose what is searched, the
    // first line of the empty query speaks as if a search ran, an action
    // of the page sends the person to another query than the empty one, or
    // listing the panes contacts a marked computer.
    let dir = temp_dir("hist-scope-empty");
    let mut h = win();
    h.share = Some(acme_list());
    let mut svc = service(&dir, &mut h);
    command(&mut svc, &mut h, 1, 1, "make", b"ok\n", T);
    let all = search_all(&mut svc, &mut h, "");
    let first = &all.hits[0];
    assert_eq!(first.source, history::SCOPE);
    assert_eq!(first.block.as_deref(), Some(history::line::LOCAL));
    assert_eq!(first.title, "A search reads this computer.");
    assert_eq!(first.detail.as_deref(), Some(history::SCOPE_DETAIL));
    assert_eq!(all.hits[1].source, pane(1));
    assert_eq!(all.note.as_deref(), Some(history::NOTE_EMPTY));
    // Enter opens the same page; its actions come back to the empty query.
    assert_eq!(
        scope_lines(&mut svc, &mut h)[1],
        "Search remote systems: Off"
    );
    remote_on_asks_which(&mut svc, &mut h);
    assert_eq!(
        search_all(&mut svc, &mut h, "").hits[0].title,
        format!("A search reads this computer. {}", history::NO_CHOICE_YET)
    );
    scope_act(
        &mut svc,
        &mut h,
        &format!("{}acme", line::GROUP),
        history::action::SEARCH_THESE,
        "",
    );
    let all = search_all(&mut svc, &mut h, "");
    assert_eq!(
        all.hits[0].title,
        "A search reads this computer and 2 marked computers in acme."
    );
    assert_eq!(all.hits[0].detail.as_deref(), Some(history::SCOPE_DETAIL));
    // Absence is shown by waiting past the time a scope rests before
    // computers are contacted, then asking the timer and the page again.
    std::thread::sleep(Duration::from_millis(remote::REST_MS + 200));
    tick(&mut svc, &mut h);
    let _ = search_all(&mut svc, &mut h, "");
    let _ = scope_lines(&mut svc, &mut h);
    tick(&mut svc, &mut h);
    assert!(contacted(&h).is_empty(), "{:?}", contacted(&h));
    // This computer off as well: nothing but the chosen group.
    scope_act(&mut svc, &mut h, line::LOCAL, history::action::OFF, "");
    assert_eq!(
        search_all(&mut svc, &mut h, "").hits[0].title,
        "A search reads 2 marked computers in acme only."
    );
    assert!(contacted(&h).is_empty(), "{:?}", contacted(&h));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_empty_querys_first_line_speaks_of_the_next_search() {
    // Broken, the future form differs from the searched one in anything
    // but its verb, or the cases with nothing to read lose their reason.
    let both = [LocalSource::Here, LocalSource::Service];
    let five = ["w1", "w2", "w3", "w4", "w5"];
    let acme = Choice::Group("acme".into());
    for (tab, scope, want) in [
        (
            tab_of(true, false, Choice::Nothing),
            scope_of(&both, &[]),
            "A search reads this computer.".to_owned(),
        ),
        (
            tab_of(true, true, Choice::Nothing),
            scope_of(&both, &[]),
            format!("A search reads this computer. {}", history::NO_CHOICE_YET),
        ),
        (
            tab_of(true, true, acme.clone()),
            scope_of(&both, &five),
            "A search reads this computer and 5 marked computers in acme.".to_owned(),
        ),
        (
            tab_of(false, true, acme.clone()),
            scope_of(&[], &five),
            "A search reads 5 marked computers in acme only.".to_owned(),
        ),
        (
            tab_of(false, true, Choice::Nothing),
            scope_of(&[], &[]),
            history::READS_NOTHING_NO_CHOICE.to_owned(),
        ),
        (
            tab_of(false, false, acme),
            scope_of(&[], &[]),
            history::READS_NOTHING.to_owned(),
        ),
    ] {
        assert_eq!(history::scope_title_ahead(&tab, &scope), want, "{tab:?}");
        let hit = history::scope_hit_ahead(&tab, &scope);
        assert_eq!(hit.title, want);
        assert_eq!(hit.detail.as_deref(), Some(history::SCOPE_DETAIL));
    }
}

/// What `views2-guest.selected-at-first` answers for `q` (the host asks it
/// right after the first page of `q`).
fn selected_at_first(svc: &mut Service, h: &mut Win, view: &str, q: &str) -> Option<u32> {
    let b = returned(svc.handle(
        h,
        crabitty_plugin_rpc::hosts::names::SELECTED_AT_FIRST,
        &(view.to_owned(), q.to_owned()).to_bytes(),
    ));
    crabitty_plugin_rpc::hosts::SelectedAtFirstResult::from_bytes(&b).unwrap()
}

#[test]
fn a_search_selects_its_first_result_with_the_line_about_it_one_up() {
    // Broken, typing words and pressing Enter opens the page "What is
    // searched" instead of the first result (the line that says what is
    // searched would be selected), a page without results or the empty
    // query's page would select a result instead of that line, or the
    // line above the first result would no longer open that page.
    let dir = temp_dir("hist-selected-first");
    let mut h = win();
    let mut svc = service(&dir, &mut h);
    command(&mut svc, &mut h, 1, 1, "make", b"ok\n", T);
    // Results: the first result is selected, the line is above it.
    let all = search_all(&mut svc, &mut h, "make");
    assert_eq!(all.hits[0].source, history::SCOPE, "{all:?}");
    assert!(all.hits[1].title.contains("make"), "{all:?}");
    assert_eq!(
        selected_at_first(&mut svc, &mut h, history::VIEW, "make"),
        Some(1)
    );
    // Up from it is the line; Enter there opens the page of what is
    // searched.
    assert_eq!(all.hits[0].block.as_deref(), Some(history::line::LOCAL));
    assert_eq!(scope_lines(&mut svc, &mut h)[0], "Search this computer: On");
    // Opened at the line it names, the page starts at its first line.
    let around = timeline(
        &mut svc,
        &mut h,
        history::SCOPE,
        Some(history::line::LOCAL),
        Direction::Around,
    )
    .unwrap();
    assert_eq!(around.blocks[0].id, history::line::LOCAL);
    assert!(!around.older, "nothing is above the first line");
    // Another view, or a query whose first page was not the last one
    // answered: no selection of its own.
    assert_eq!(selected_at_first(&mut svc, &mut h, "other", "make"), None);
    assert_eq!(
        selected_at_first(&mut svc, &mut h, history::VIEW, "mak"),
        None
    );
    // No results: the page still names its first result, the place after
    // the line, so that one that comes later (a log still loading) is
    // selected then; the window selects the line while there is none.
    let none = search_all(&mut svc, &mut h, "no-such-command-anywhere");
    assert_eq!(none.hits.len(), 1, "{none:?}");
    assert_eq!(none.hits[0].source, history::SCOPE);
    assert_eq!(
        selected_at_first(&mut svc, &mut h, history::VIEW, "no-such-command-anywhere"),
        Some(1)
    );
    // The empty query: the line is selected, the panes come after it.
    let empty = search_all(&mut svc, &mut h, "");
    assert_eq!(empty.hits[0].source, history::SCOPE);
    assert_eq!(selected_at_first(&mut svc, &mut h, history::VIEW, ""), None);
    // The same search asked again selects its first result again.
    let _ = search_all(&mut svc, &mut h, "make");
    assert_eq!(
        selected_at_first(&mut svc, &mut h, history::VIEW, "make"),
        Some(1)
    );
    let _ = std::fs::remove_dir_all(&dir);
}
