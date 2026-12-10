//! The History screen in the client: a scripted link whose reading is
//! scripted too (the questions it was asked, the answers the test gives),
//! decoded outer input, and an outer vt-core engine that receives every
//! byte the client writes.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_core::layout::PaneId;
use crabitty_core::session::Role;
use crabitty_core::views::{
    Block, BlockDetails, Body, FieldValue, Hit, Hits, Output, Page, Tone, ViewAnswer, ViewRequest,
};
use crabitty_vt_core::{Config, Screen, Size, Terminal};

use super::Exit;
use super::fake::{self, AuditScript, PaneHandle, Script};
use super::history::{self, HistoryNews, HistorySources, Switch};
use super::link::{Cmd, Update};
use super::state::{App, AppConfig};
use crate::caps::OuterCaps;
use crate::input::InputDecoder;

struct H {
    app: App,
    script: Arc<Mutex<Script>>,
    outer: Terminal,
    decoder: InputDecoder,
    now: Instant,
    out: Vec<u8>,
    pane: PaneHandle,
}

fn caps() -> OuterCaps {
    OuterCaps {
        osc52: true,
        bracketed_paste: true,
        sgr_mouse: true,
        ..OuterCaps::default()
    }
}

const PREFIX: &[u8] = b"\x02";
const ESC: &[u8] = b"\x1b";
const ENTER: &[u8] = b"\r";
const ALT_LEFT: &[u8] = b"\x1b[1;3D";
const BACKSPACE: &[u8] = b"\x7f";

impl H {
    fn with(cfg: AppConfig, script: impl FnOnce(&mut Script)) -> Self {
        let (link, s) = fake::link();
        script(&mut s.lock().unwrap());
        let now = Instant::now();
        let app = App::new(cfg, link, caps(), (80, 24), now);
        let (p, pane) = fake::pane(80, 23);
        let mut h = Self {
            app,
            script: s,
            outer: Terminal::new(Config {
                size: Size::new(80, 24),
                ..Config::default()
            }),
            decoder: InputDecoder::default(),
            now,
            out: Vec::new(),
            pane,
        };
        h.push(Update::Size { cols: 80, rows: 23 });
        h.push(Update::PaneAdded {
            pane: PaneId(1),
            handle: p,
        });
        h.push(fake::layout("work", vec![fake::tab(1, 1)], 0));
        h.poll();
        h.frame();
        h
    }

    fn new() -> Self {
        Self::with(AppConfig::default(), |_| {})
    }

    fn push(&self, u: Update) {
        self.script.lock().unwrap().push(u);
    }

    fn audit(&self) -> Arc<Mutex<AuditScript>> {
        self.script.lock().unwrap().audit.clone()
    }

    fn poll(&mut self) {
        self.app.poll_link(self.now);
    }

    fn frame(&mut self) -> Vec<u8> {
        self.now += Duration::from_millis(20);
        let mut out = Vec::new();
        self.app.render(self.now, &mut out);
        self.outer.advance(&out);
        self.out.extend_from_slice(&out);
        out
    }

    /// Time passes (a search's pause), then a frame.
    fn later(&mut self) {
        self.now += Duration::from_millis(400);
        self.poll();
        self.frame();
    }

    fn type_bytes(&mut self, b: &[u8]) {
        self.now += Duration::from_millis(1);
        let mut evs = self.decoder.feed(b, self.now);
        evs.extend(self.decoder.timeout(self.now + Duration::from_millis(100)));
        for e in evs {
            self.app.input(e, self.now);
        }
        self.poll();
        self.frame();
    }

    /// The reading says `news`; the client takes it and draws.
    fn say(&mut self, news: HistoryNews) {
        self.audit().lock().unwrap().news.push(news);
        self.poll();
        self.frame();
    }

    /// The reading answers the newest question that `matches`.
    fn answer(&mut self, matches: impl Fn(&ViewRequest) -> bool, answer: ViewAnswer) {
        self.audit().lock().unwrap().answer(matches, answer);
        self.poll();
        self.frame();
        self.frame();
    }

    fn screen(&self) -> String {
        (0..self.outer.size().rows)
            .map(|r| self.outer.grid().active_row(r).expect("row").text())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn row(&self, r: u16) -> String {
        self.outer.grid().active_row(r).expect("row").text()
    }

    fn asks(&self) -> Vec<ViewRequest> {
        self.audit()
            .lock()
            .unwrap()
            .asks
            .iter()
            .map(|(_, r, _)| r.clone())
            .collect()
    }

    fn open(&mut self) {
        self.type_bytes(PREFIX);
        self.type_bytes(b"h");
        assert!(self.app.history_open(), "{}", self.screen());
    }
}

fn is_search(q: &str) -> impl Fn(&ViewRequest) -> bool + '_ {
    move |r| matches!(r, ViewRequest::Search { query, .. } if query == q)
}

fn is_timeline(r: &ViewRequest) -> bool {
    matches!(r, ViewRequest::Timeline { .. })
}

fn is_details(r: &ViewRequest) -> bool {
    matches!(r, ViewRequest::Details { .. })
}

const SOURCE: &str = "service|00000000000000cc|3";

fn hits() -> ViewAnswer {
    ViewAnswer::Hits(Ok(Hits {
        hits: vec![Hit {
            source: SOURCE.into(),
            block: Some("s7".into()),
            title: "make test".into(),
            detail: Some("work \u{203a} box".into()),
            excerpt: None,
            badges: Vec::new(),
            tone: Tone::Normal,
            at: Some(1_700_000_000_000),
        }],
        next: None,
        note: None,
        pending: false,
        selected: None,
    }))
}

fn block(body: Body) -> Block {
    Block {
        id: "s7".into(),
        command: "make test".into(),
        detail: Some("/srv/app".into()),
        badges: Vec::new(),
        tone: Tone::Normal,
        started: Some(1_700_000_000_000),
        ended: Some(1_700_000_001_000),
        exit: Some(0),
        body,
    }
}

fn page(body: Body) -> ViewAnswer {
    ViewAnswer::Page(Ok(Page {
        title: "work \u{203a} pane 3".into(),
        blocks: vec![block(body)],
        older: false,
        newer: false,
        note: None,
        pending: false,
    }))
}

fn details() -> ViewAnswer {
    ViewAnswer::Details(Ok(BlockDetails {
        title: "make test".into(),
        fields: vec![
            ("Folder".into(), FieldValue::Text("/srv/app-details".into())),
            ("Exit status".into(), FieldValue::Exit(0)),
        ],
        actions: vec![("pane".into(), "Show this pane's history".into())],
    }))
}

/// The query "make", its hits, the play-by-play of the first, and its
/// details.
fn to_details(h: &mut H) {
    h.open();
    h.type_bytes(b"make");
    h.later();
    assert!(h.asks().iter().any(is_search("make")), "{:?}", h.asks());
    h.answer(is_search("make"), hits());
    assert!(h.screen().contains("make test"), "{}", h.screen());
    h.type_bytes(ENTER);
    h.answer(is_timeline, page(Body::Lines(vec!["all green".into()])));
    assert!(h.screen().contains("all green"), "{}", h.screen());
    h.type_bytes(ENTER);
    h.answer(is_details, details());
}

#[test]
fn the_prefix_then_h_opens_and_closes_the_screen_and_q_closes_it_too() {
    // Broken, the key would do nothing, open the screen without asking
    // the reading what a search reads, leave it open, or keep its reading
    // (and its connections) alive after it closed.
    let mut h = H::new();
    h.open();
    assert_eq!(h.script.lock().unwrap().audit_opens, 1);
    assert!(h.asks().iter().any(is_search("")), "{:?}", h.asks());
    assert!(h.row(0).contains("History"), "{}", h.screen());
    assert!(h.row(0).contains("Search:"), "{}", h.screen());
    h.type_bytes(PREFIX);
    h.type_bytes(b"h");
    assert!(!h.app.history_open());
    assert_eq!(h.audit().lock().unwrap().ended, 1);
    // `q` on an empty query closes it.
    h.open();
    h.type_bytes(b"q");
    assert!(!h.app.history_open());
    assert_eq!(h.audit().lock().unwrap().ended, 2);
    // The palette's entry opens it too.
    h.type_bytes(PREFIX);
    h.type_bytes(b":");
    h.type_bytes(b"history\r");
    assert!(h.app.history_open(), "{}", h.screen());
}

#[test]
fn a_persons_own_binding_of_h_wins_and_the_prefix_still_works_inside() {
    // Broken, the new default would take a key the person gave to
    // another action, or the screen would swallow the prefix so that
    // detaching (and every other prefix key) stopped working.
    let mut c = crabitty_config::Config::default();
    c.client.prefix_keys.insert(
        "h".into(),
        crabitty_config::remote::ClientAction::parse("new_tab").unwrap(),
    );
    let (cfg, _) = AppConfig::from_config(&c, &caps());
    let mut h = H::with(cfg, |_| {});
    h.type_bytes(PREFIX);
    h.type_bytes(b"h");
    assert!(!h.app.history_open());
    assert_eq!(
        h.script.lock().unwrap().last_sent().cloned(),
        Some(Cmd::NewTab)
    );
    let mut h = H::new();
    h.open();
    h.type_bytes(PREFIX);
    h.type_bytes(b"d");
    assert_eq!(h.app.exit(), Some(&Exit::Detached));
}

#[test]
fn the_query_then_enter_then_enter_reaches_the_details() {
    // Broken, typing would not reach the query (or reach the pane behind
    // the screen), Enter would not open the play-by-play of the hit, or a
    // second Enter would not open its details.
    let mut h = H::new();
    to_details(&mut h);
    let s = h.screen();
    assert!(s.contains("/srv/app-details"), "{s}");
    assert!(h.row(0).contains("Details"), "{s}");
    assert!(
        h.pane.take_written().is_empty(),
        "nothing typed reaches the pane behind the screen"
    );
    // A digit runs the details' action.
    h.type_bytes(b"1");
    assert!(
        h.asks()
            .iter()
            .any(|r| matches!(r, ViewRequest::Action { action, .. } if action == "pane")),
        "{:?}",
        h.asks()
    );
}

#[test]
fn back_keys_go_back_one_screen_at_a_time_and_close_from_an_empty_query() {
    // Broken, Esc, Alt+Left or Backspace would leave the screen at once
    // or not go back, and the person could not get back to the search.
    let mut h = H::new();
    to_details(&mut h);
    h.type_bytes(ESC);
    assert!(h.app.history_screen().unwrap().nav().page().is_some());
    h.type_bytes(ALT_LEFT);
    assert_eq!(h.app.history_screen().unwrap().nav().query(), Some("make"));
    h.type_bytes(BACKSPACE);
    assert_eq!(h.app.history_screen().unwrap().nav().query(), Some("mak"));
    // Esc clears the query, Esc again closes.
    h.type_bytes(ESC);
    assert_eq!(h.app.history_screen().unwrap().nav().query(), Some(""));
    h.type_bytes(ESC);
    assert!(!h.app.history_open());
}

#[test]
fn the_two_shortcuts_turn_the_switches_and_the_status_line_shows_them() {
    // Broken, Alt+r and Alt+l would type into the query instead of
    // turning the switches, or the status line would not say which of
    // this computer and the marked computers a search reads.
    let mut h = H::new();
    h.open();
    h.say(HistoryNews::Sources(HistorySources {
        sessions_on: "box".into(),
        windows: true,
        here: "box".into(),
        marked: 3,
    }));
    h.say(HistoryNews::Switches {
        local: true,
        remote: false,
    });
    let status = h.row(23);
    assert!(
        status.contains("[x] This computer  [ ] Marked computers"),
        "{status}"
    );
    h.type_bytes(b"\x1br");
    h.type_bytes(b"\x1bl");
    assert_eq!(
        h.audit().lock().unwrap().flips,
        vec![Switch::Remote, Switch::Local]
    );
    assert_eq!(h.app.history_screen().unwrap().nav().query(), Some(""));
    h.say(HistoryNews::Switches {
        local: false,
        remote: true,
    });
    assert!(
        h.row(23)
            .contains("[ ] This computer  [x] Marked computers"),
        "{}",
        h.row(23)
    );
}

#[test]
fn the_logs_are_named_for_what_they_are_wherever_the_client_runs() {
    // Broken, the screen would call the daemon's log by another machine's
    // name, offer this computer's windows where they cannot be read, or
    // speak of marked computers that the computer the client runs on does
    // not have.
    let mut h = H::new();
    h.open();
    // Attached to this computer's daemon.
    h.say(HistoryNews::Sources(HistorySources {
        sessions_on: "box".into(),
        windows: true,
        here: "box".into(),
        marked: 2,
    }));
    let line = h.row(1);
    assert!(line.contains("Sessions on box"), "{line}");
    assert!(line.contains("Windows on this computer"), "{line}");
    assert!(line.contains("Marked computers: 2"), "{line}");
    // Attached over ssh: the windows of that computer are not reachable.
    let s = HistorySources {
        sessions_on: "far".into(),
        windows: false,
        here: "box".into(),
        marked: 2,
    };
    assert!(s.line().contains("Sessions on far"));
    assert!(s.line().contains(history::WINDOWS_HIDDEN));
    assert!(!s.line().contains("Windows on this computer"));
    // The client runs on the other computer itself, where nothing is
    // marked.
    h.say(HistoryNews::Sources(HistorySources {
        sessions_on: "far".into(),
        windows: true,
        here: "far".into(),
        marked: 0,
    }));
    h.say(HistoryNews::Switches {
        local: true,
        remote: false,
    });
    assert!(
        h.row(1).contains("Marked computers: none on far"),
        "{}",
        h.row(1)
    );
    assert!(
        h.row(23).contains("[ ] Marked computers: none on far"),
        "{}",
        h.row(23)
    );
}

#[test]
fn the_screen_is_refused_to_a_shared_account_and_a_read_only_attachment() {
    // Broken, another account's session or a watching attachment would
    // be offered the owner's audit log (the daemon refuses it anyway, but
    // the client must not ask).
    for who in ["shared", "read-only", "no admin"] {
        let mut h = H::with(AppConfig::default(), |s| match who {
            "shared" => s.guest_of = Some("dana".into()),
            "read-only" => {
                let mut i = fake::info("work");
                i.role = Role::ReadOnly;
                s.info = Some(i);
            }
            _ => s.no_admin = true,
        });
        h.type_bytes(PREFIX);
        h.type_bytes(b"h");
        assert!(!h.app.history_open(), "{who}");
        assert_eq!(h.script.lock().unwrap().audit_opens, 0, "{who}");
        assert!(
            h.row(23).contains(history::NOT_OWNER),
            "{who}: {}",
            h.row(23)
        );
    }
    // The link itself may refuse (a paired device, a tmux server).
    let mut h = H::with(AppConfig::default(), |s| {
        s.audit_refused = Some(history::NOT_OWNER.into());
    });
    h.type_bytes(PREFIX);
    h.type_bytes(b"h");
    assert!(!h.app.history_open());
    assert!(h.row(23).contains(history::NOT_OWNER), "{}", h.row(23));
}

#[test]
fn a_resize_prepares_the_play_by_play_again_at_the_new_width() {
    // Broken, a narrower terminal would keep the old width's rows (cut or
    // wrapped twice), as a window's tab never does.
    let mut h = H::new();
    h.open();
    h.type_bytes(b"make");
    h.later();
    h.answer(is_search("make"), hits());
    h.type_bytes(ENTER);
    h.answer(is_timeline, page(Body::Lines(vec!["all green".into()])));
    assert_eq!(
        h.app
            .history_screen()
            .unwrap()
            .nav()
            .page()
            .unwrap()
            .width(),
        80
    );
    h.app.resize(60, 24);
    h.outer.resize(Size::new(60, 24));
    h.frame();
    let screen = h.app.history_screen().unwrap();
    assert_eq!(screen.size().0, 60);
    assert_eq!(screen.nav().page().unwrap().width(), 60);
    assert!(h.screen().contains("all green"), "{}", h.screen());
}

#[test]
fn stored_output_in_the_play_by_play_cannot_change_the_clients_own_terminal() {
    // Broken, a command's stored output would reach this client's own
    // terminal: set its clipboard or title, switch its screen, plant a
    // link, or make a terminal answer a query into the session's input.
    let hostile = b"visible-text\x1b]52;c;cHduZWQ=\x07\x1b]0;PWNED\x07\x1b[?1049h\
        \x1b]8;;http://evil.example/\x07link\x1b]8;;\x07\x1bP+q544e\x1b\\\x1b[c\x1b[6n\
        \x1b]10;?\x07\x07 end\r\n";
    let mut h = H::new();
    h.open();
    h.type_bytes(b"make");
    h.later();
    h.answer(is_search("make"), hits());
    h.type_bytes(ENTER);
    let start = h.out.len();
    h.answer(
        is_timeline,
        page(Body::Output(Output {
            bytes: hostile.to_vec(),
            cols: 80,
            cut_before: 0,
            tail: None,
        })),
    );
    h.frame();
    assert!(h.screen().contains("visible-text"), "{}", h.screen());
    let written = &h.out[start..];
    for bad in [
        &b"\x1b]52"[..],
        b"PWNED",
        b"\x1b[?1049",
        b"\x1b]8;;http",
        b"\x1bP",
        b"\x1b[6n",
        b"\x1b[c",
        b"\x1b]10",
    ] {
        assert!(
            !written.windows(bad.len()).any(|w| w == bad),
            "{:?} reached the client's terminal",
            String::from_utf8_lossy(bad)
        );
    }
    assert!(!h.outer.title().contains("PWNED"));
    assert_eq!(h.outer.active_screen(), Screen::Primary);
    let screen = h.app.history_screen().unwrap();
    assert!(
        !screen.display().has_replies(),
        "the display answers nothing"
    );
    assert!(
        h.pane.take_written().is_empty(),
        "nothing went to the session's input"
    );
}

#[test]
fn the_wheel_scrolls_and_a_double_click_opens_what_is_under_it() {
    // Broken, the pointer would reach a pane behind the screen, or a
    // click and a double click would not select and open a hit as in a
    // window's tab.
    let mut h = H::new();
    h.open();
    h.type_bytes(b"make");
    h.later();
    h.answer(is_search("make"), hits());
    // The first hit is drawn on the display's first rows (row 2 of the
    // screen, under the two lines of the screen).
    let row = (0..24u16)
        .find(|r| h.row(*r).contains("make test") && *r >= history::HEADER_ROWS)
        .expect("the hit is drawn");
    let click = |r: u16| format!("\x1b[<0;5;{}M\x1b[<0;5;{}m", r + 1, r + 1);
    h.type_bytes(click(row).as_bytes());
    h.type_bytes(click(row).as_bytes());
    assert!(
        h.asks().iter().any(is_timeline),
        "a double click opens the hit: {:?}",
        h.asks()
    );
    assert!(h.pane.take_written().is_empty());
}

#[test]
fn a_long_machine_name_never_pushes_the_other_parts_off_the_line() {
    // Broken, a long machine name (a Mac's name in a managed network is
    // often 70 characters) would push "Windows on this computer" and the
    // marked computers off the right edge of the screen, or the line would
    // be wider than the screen.
    let name = format!("sat12-{}", "a".repeat(64));
    assert_eq!(name.chars().count(), 70);
    let width = |l: &str| usize::from(crate::app::status::width(l));
    let marked = HistorySources {
        sessions_on: name.clone(),
        windows: true,
        here: name.clone(),
        marked: 3,
    };
    for cols in [100usize, 80] {
        let l = marked.line_in(cols);
        assert!(width(&l) <= cols, "{cols}: {l}");
        assert!(l.contains("Sessions on sat12-"), "{cols}: {l}");
        assert!(l.contains('\u{2026}'), "the name is shortened: {l}");
        assert!(l.contains("Windows on this computer"), "{cols}: {l}");
        assert!(l.contains("Marked computers: 3"), "{cols}: {l}");
    }
    // At 40 columns the parts take their shortest words.
    let l = marked.line_in(40);
    assert!(width(&l) <= 40, "{l}");
    assert_eq!(l, "Sessions \u{b7} Windows here \u{b7} Marked: 3");
    // Nothing marked on this computer, whose name is as long: where is
    // left out before a part is.
    let none = HistorySources {
        marked: 0,
        ..marked.clone()
    };
    let l = none.line_in(80);
    assert!(width(&l) <= 80, "{l}");
    assert!(l.contains("Windows on this computer"), "{l}");
    assert!(l.ends_with("Marked computers: none"), "{l}");
    let l = none.line_in(100);
    assert!(width(&l) <= 100, "{l}");
    assert!(l.contains("Marked computers: none"), "{l}");
    assert_eq!(
        none.line_in(40),
        "Sessions \u{b7} Windows here \u{b7} Marked: none"
    );
    // Attached over ssh: the sentence about windows takes its short forms.
    let far = HistorySources {
        windows: false,
        ..marked.clone()
    };
    for cols in [100usize, 80, 40] {
        let l = far.line_in(cols);
        assert!(width(&l) <= cols, "{cols}: {l}");
        assert!(
            l.contains(history::WINDOWS_HIDDEN_SHORT) || l.contains("Windows: not here"),
            "{cols}: {l}"
        );
        assert!(l.contains("Marked"), "{cols}: {l}");
    }
    // A short name keeps the whole line when it fits, and a screen
    // narrower than the shortest words has the line cut, never wider.
    let short = HistorySources {
        sessions_on: "box".into(),
        windows: true,
        here: "box".into(),
        marked: 2,
    };
    assert_eq!(short.line_in(80), short.line());
    for cols in [0usize, 1, 10, 20] {
        assert!(width(&short.line_in(cols)) <= cols, "{cols}");
    }
    // On the screen itself (80 columns): the whole second row fits.
    let mut h = H::new();
    h.open();
    h.say(HistoryNews::Sources(marked));
    let row = h.row(1);
    assert!(row.contains("Windows on this computer"), "{row}");
    assert!(row.contains("Marked computers: 3"), "{row}");
}

/// The audit log's source id of the line about what is searched and of
/// the page it opens, and the id of that page's first line (the audit
/// log's `history::SCOPE` and `history::line::LOCAL`; this crate does not
/// link the audit log, and to the screen they are a source and a block
/// like any other).
const SCOPE: &str = "scope";
const SCOPE_FIRST_LINE: &str = "local";
const UP: &[u8] = b"\x1b[A";

#[test]
fn the_first_result_is_selected_below_the_scope_line_whose_page_opens_and_back_returns() {
    // Broken, the screen would select the line about what is searched
    // instead of the first result the reading said to select (so Enter
    // would not open the command), Up would not reach that line, Enter on
    // it would not ask for its page or not show the page at its first
    // line, or Esc would not bring the search back with its words.
    let mut h = H::new();
    h.open();
    h.type_bytes(b"make");
    h.later();
    let scope_line = Hit {
        source: SCOPE.into(),
        block: Some(SCOPE_FIRST_LINE.into()),
        title: "Searching this computer.".into(),
        detail: Some("Press Enter to change what is searched.".into()),
        ..Hit::default()
    };
    let ViewAnswer::Hits(Ok(mut found)) = hits() else {
        unreachable!("hits() answers hits");
    };
    found.hits.insert(0, scope_line);
    found.selected = Some(1);
    h.answer(is_search("make"), ViewAnswer::Hits(Ok(found)));
    let nav = h.app.history_screen().unwrap().nav();
    assert_eq!(
        nav.hits_shown().map(<[Hit]>::len),
        Some(2),
        "{}",
        h.screen()
    );
    assert_eq!(
        nav.selected_hit().map(|x| x.title.as_str()),
        Some("make test"),
        "{}",
        h.screen()
    );
    assert!(
        h.screen().contains("Searching this computer."),
        "{}",
        h.screen()
    );
    // Up: the line about what is searched.
    h.type_bytes(UP);
    let nav = h.app.history_screen().unwrap().nav();
    assert_eq!(
        nav.selected_hit().map(|x| x.source.as_str()),
        Some(SCOPE),
        "{}",
        h.screen()
    );
    // Enter: its page, asked for at its first line.
    h.type_bytes(ENTER);
    assert!(
        h.asks().iter().any(|r| matches!(
            r,
            ViewRequest::Timeline { source, anchor, .. }
                if source == SCOPE && anchor.as_deref() == Some(SCOPE_FIRST_LINE)
        )),
        "{:?}",
        h.asks()
    );
    let line = |id: &str, text: &str| Block {
        id: id.into(),
        command: text.into(),
        detail: None,
        badges: Vec::new(),
        tone: Tone::Normal,
        started: None,
        ended: None,
        exit: None,
        body: Body::Lines(Vec::new()),
    };
    h.answer(
        is_timeline,
        ViewAnswer::Page(Ok(Page {
            title: "What is searched".into(),
            blocks: vec![
                line(SCOPE_FIRST_LINE, "Search this computer: On"),
                line("remote", "Search remote systems: Off"),
            ],
            older: false,
            newer: false,
            note: None,
            pending: false,
        })),
    );
    let nav = h.app.history_screen().unwrap().nav();
    assert_eq!(
        nav.selected_block(),
        Some(SCOPE_FIRST_LINE),
        "{}",
        h.screen()
    );
    assert!(
        h.screen().contains("Search this computer: On"),
        "{}",
        h.screen()
    );
    assert!(h.row(0).contains("What is searched"), "{}", h.screen());
    // Esc: back to the search, its words kept.
    h.type_bytes(ESC);
    let nav = h.app.history_screen().unwrap().nav();
    assert_eq!(nav.query(), Some("make"), "{}", h.screen());
    assert!(nav.page().is_none());
    assert!(h.screen().contains("make test"), "{}", h.screen());
}
