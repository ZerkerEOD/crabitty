//! Closing a whole window: the question (only when something runs), its
//! three answers, the name field, the tick box, the two settings that do
//! not ask, the quiet paths of a window where nothing runs, and quitting
//! with several windows. Session windows run against a scripted link;
//! plain windows run real programs in a private home against a scripted
//! daemon (the hand-over's own harness).

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Instant;

use crabitty_config::model::ConfirmClose;
use crabitty_config::{ActionRef, Config, Sources};
use crabitty_session_proto::intent::{Intent, SizePolicy};
use crabitty_session_proto::layout::PaneFacts;

use super::super::session_tests::{
    FakeLink, TestHost, info, layout_update, local_window, split_layout, window_with,
};
use super::*;
use crate::layout::PaneId;
use crate::session::{
    ConnectionState, EndAll, LayoutView, Role, SessionConnector, SessionInfo, SessionSummary,
    SessionUpdate, ViewMode,
};

const BIN: &str = crabitty_brand::BINARY_NAME;

/// A private folder for a config file.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("close-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch folder");
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// What every window of these tests starts from, as a user file.
const FILE: &str = "[window]\npadding = 0\n";

/// Makes `dir/config.toml` the window's user config file.
fn user_file(w: &TerminalWindow, dir: &std::path::Path) -> Sources {
    let user = dir.join("config.toml");
    std::fs::write(&user, FILE).expect("the file is written");
    let sources = Sources {
        user: Some(user),
        ..Sources::default()
    };
    w.process_state().config().know_sources(&sources);
    sources
}

/// The `on_close` line of the user file, or nothing.
fn saved(sources: &Sources) -> String {
    std::fs::read_to_string(sources.user.as_ref().unwrap())
        .unwrap_or_default()
        .lines()
        .find(|l| l.starts_with("on_close"))
        .unwrap_or_default()
        .to_owned()
}

fn config(policy: OnClose) -> Config {
    let mut c = Config::default();
    c.window.padding = 0;
    c.sessions.on_close = policy;
    c
}

/// What the daemon says of one pane: whether a program runs in it, and
/// since when a command runs (an integrated shell).
fn fact(p: PaneId, running: Option<bool>, since: Option<u64>) -> (PaneId, PaneFacts) {
    (
        p,
        PaneFacts {
            pane: crabitty_session_proto::ids::PaneId(p.0),
            instance: crabitty_session_proto::ids::Instance(1),
            profile: None,
            program: "sh".into(),
            integrated: since.is_some(),
            exited: None,
            command_since_ms: since,
            program_running: running,
            monitor_activity: false,
            monitor_silence_s: 0,
        },
    )
}

/// The layout of `l` with these facts.
fn layout_with(
    l: crate::session_layout::SessionLayout,
    rev: u64,
    facts: Vec<(PaneId, PaneFacts)>,
) -> SessionUpdate {
    SessionUpdate::Layout(Box::new(LayoutView {
        name: "work".into(),
        layout: l,
        rev,
        facts,
        daemon_now_ms: 0,
        received: Instant::now(),
    }))
}

/// A window that shows the session "work" (one tab, two panes) in which
/// a program runs, in a shell that has the question.
fn session_window_on(link: &FakeLink, c: Config) -> (TerminalWindow, TestHost) {
    session_window_running(link, c, Some(true), None)
}

/// The same with what the daemon says of the second pane (the first one
/// is idle): `running` and `since` as in [`fact`]; `None, None` for a
/// pane it has no facts of.
fn session_window_running(
    link: &FakeLink,
    c: Config,
    running: Option<bool>,
    since: Option<u64>,
) -> (TerminalWindow, TestHost) {
    let (mut w, mut host) = window_with(c, link);
    let (l, a, b) = split_layout();
    let mut facts = vec![fact(a, Some(false), None)];
    if running.is_some() || since.is_some() {
        facts.push(fact(b, running, since));
    }
    link.push(layout_with(l, 1, facts));
    link.push(SessionUpdate::Size {
        cols: 80,
        rows: 24,
        policy: SizePolicy::Smallest,
    });
    w.on_wake(&mut host, Instant::now());
    host.close_dialog = true;
    (w, host)
}

fn session_window(policy: OnClose) -> (TerminalWindow, TestHost, FakeLink) {
    let link = FakeLink::default();
    let (w, host) = session_window_on(&link, config(policy));
    (w, host, link)
}

/// Answers the question the shell was asked last.
fn answer(w: &mut TerminalWindow, host: &mut TestHost, choice: CloseChoice, remember: bool) {
    let id = host.asked.last().expect("a question").0;
    w.answer_close(
        host,
        id,
        CloseAnswer {
            choice,
            remember,
            name: None,
        },
    );
}

/// The session was told to end.
fn told_to_end(link: &FakeLink) -> bool {
    link.intents().iter().any(|i| {
        matches!(
            i,
            Intent::CloseTab {
                confirmed: true,
                ..
            }
        )
    })
}

fn ended(w: &mut TerminalWindow, host: &mut TestHost, link: &FakeLink) {
    link.push(SessionUpdate::Ended { code: Some(0) });
    w.on_wake(host, Instant::now());
}

// ------------------------------------------------------- session windows

#[test]
fn a_session_window_asks_once_and_says_how_to_come_back() {
    let (mut w, mut host, link) = session_window(OnClose::Ask);
    assert!(!w.close_requested(&mut host));
    assert_eq!(host.asked.len(), 1);
    assert!(host.confirms.is_empty(), "one question, not two");
    let p = &host.asked[0].1;
    assert_eq!(p.title, "Close this window?");
    assert_eq!(
        p.detail,
        format!(
            "This window shows the session work. Detach leaves the session running. To come \
             back, run {BIN} attach -t work, or choose Sessions\u{2026} in the new-tab menu. \
             Close ends the session and every program in it."
        )
    );
    assert_eq!(
        (p.detach.as_str(), p.close.as_str(), p.remember.as_str()),
        ("Detach", "Close", "Do not ask again")
    );
    assert!(!link.detached() && !host.closed);
    // A second request while the question is open asks nothing new.
    assert!(!w.close_requested(&mut host));
    w.perform(&mut host, &ActionRef::parse("close_window").unwrap())
        .unwrap();
    assert_eq!(host.asked.len(), 1);
    assert!(!link.detached() && !host.closed);
}

#[test]
fn detach_on_a_session_window_leaves_the_session_running() {
    let (mut w, mut host, link) = session_window(OnClose::Ask);
    w.perform(&mut host, &ActionRef::parse("close_window").unwrap())
        .unwrap();
    assert_eq!(host.asked.len(), 1);
    answer(&mut w, &mut host, CloseChoice::Detach, false);
    assert!(link.detached() && host.closed);
    assert!(!told_to_end(&link));
}

#[test]
fn close_on_a_session_window_ends_the_session_and_then_closes() {
    let (mut w, mut host, link) = session_window(OnClose::Ask);
    assert!(!w.close_requested(&mut host));
    answer(&mut w, &mut host, CloseChoice::Close, false);
    assert!(told_to_end(&link));
    assert_eq!(w.banner(), Some("Ending the session\u{2026}"));
    assert!(!host.closed && !link.detached(), "it waits for the end");
    ended(&mut w, &mut host, &link);
    assert!(host.closed && link.detached());
}

#[test]
fn a_second_request_while_the_session_ends_closes_at_once() {
    let (mut w, mut host, link) = session_window(OnClose::Ask);
    assert!(!w.close_requested(&mut host));
    answer(&mut w, &mut host, CloseChoice::Close, false);
    assert!(w.close_requested(&mut host), "nothing is left to ask");
    assert_eq!(host.asked.len(), 1);
    assert!(link.detached());
}

#[test]
fn cancel_on_a_session_window_changes_nothing() {
    let (mut w, mut host, link) = session_window(OnClose::Ask);
    assert!(!w.close_requested(&mut host));
    answer(&mut w, &mut host, CloseChoice::Cancel, true);
    assert!(!host.closed && !link.detached() && !told_to_end(&link));
    assert_eq!(w.config().sessions.on_close, OnClose::Ask, "nothing stored");
    assert_eq!(w.banner(), None);
    // An answer to a question that is gone does nothing either.
    answer(&mut w, &mut host, CloseChoice::Close, false);
    assert!(!host.closed && !told_to_end(&link));
    // The next request asks again.
    assert!(!w.close_requested(&mut host));
    assert_eq!(host.asked.len(), 2);
}

#[test]
fn the_detach_setting_lets_go_of_a_session_without_a_question() {
    let (mut w, mut host, link) = session_window(OnClose::Detach);
    assert!(w.close_requested(&mut host));
    assert!(link.detached() && !told_to_end(&link));
    assert!(host.asked.is_empty() && host.confirms.is_empty());
    let (mut w, mut host, link) = session_window(OnClose::Detach);
    w.perform(&mut host, &ActionRef::parse("close_window").unwrap())
        .unwrap();
    assert!(host.closed && link.detached());
    assert!(host.asked.is_empty());
}

#[test]
fn the_close_setting_ends_a_session_without_a_question() {
    let (mut w, mut host, link) = session_window(OnClose::Close);
    assert!(!w.close_requested(&mut host));
    assert!(host.asked.is_empty() && host.confirms.is_empty());
    assert!(told_to_end(&link));
    assert!(!host.closed);
    ended(&mut w, &mut host, &link);
    assert!(host.closed && link.detached());
}

#[test]
fn an_idle_session_window_asks_too() {
    // Broken, closing a session window where nothing runs would let go of
    // the session without a word, and the person would not learn that it
    // keeps running.
    let link = FakeLink::default();
    let (mut w, mut host) = session_window_running(&link, config(OnClose::Ask), Some(false), None);
    assert!(!w.close_requested(&mut host));
    assert_eq!(host.asked.len(), 1);
    assert!(host.confirms.is_empty());
    assert!(!link.detached() && !told_to_end(&link) && !host.closed);
    let p = &host.asked[0].1;
    assert_eq!(p.close_all.as_deref(), Some("Close all"));
    assert_eq!(p.no_detach, None);
    // The action asks the same.
    let link = FakeLink::default();
    let (mut w, mut host) = session_window_running(&link, config(OnClose::Ask), Some(false), None);
    w.perform(&mut host, &ActionRef::parse("close_window").unwrap())
        .unwrap();
    assert_eq!(host.asked.len(), 1);
    assert!(!host.closed && !link.detached());
}

#[test]
fn a_session_window_whose_facts_are_not_known_asks() {
    // No facts of a pane yet, and facts that cannot tell.
    for running in [None, Some(None)] {
        let link = FakeLink::default();
        let (mut w, mut host) = match running {
            None => {
                let (mut w, mut host) = window_with(config(OnClose::Ask), &link);
                let (l, _, _) = split_layout();
                link.push(layout_update(l, 1));
                w.on_wake(&mut host, Instant::now());
                host.close_dialog = true;
                (w, host)
            }
            Some(r) => session_window_running(&link, config(OnClose::Ask), r, None),
        };
        assert!(!w.close_requested(&mut host), "{running:?}");
        assert_eq!(host.asked.len(), 1, "{running:?}");
        assert!(!link.detached() && !host.closed);
    }
    // A command runs in an integrated shell although its program is not
    // in the foreground (yet): something runs.
    let link = FakeLink::default();
    let (mut w, mut host) =
        session_window_running(&link, config(OnClose::Ask), Some(false), Some(5));
    assert!(!w.close_requested(&mut host));
    assert_eq!(host.asked.len(), 1);
}

#[test]
fn a_session_window_asks_whether_or_not_its_program_ended() {
    // Broken, the window would let go of its session quietly once the
    // program in it ended, though the person was not told the session
    // stays.
    let link = FakeLink::default();
    let (mut w, mut host) = window_with(config(OnClose::Ask), &link);
    host.close_dialog = true;
    let (l, a, b) = split_layout();
    link.push(layout_with(
        l.clone(),
        1,
        vec![fact(a, Some(false), None), fact(b, Some(true), None)],
    ));
    w.on_wake(&mut host, Instant::now());
    assert!(!w.close_requested(&mut host));
    answer(&mut w, &mut host, CloseChoice::Cancel, false);
    // The daemon's next document: the program ended.
    link.push(layout_with(
        l,
        2,
        vec![fact(a, Some(false), None), fact(b, Some(false), None)],
    ));
    w.on_wake(&mut host, Instant::now());
    assert!(!w.close_requested(&mut host));
    assert_eq!(host.asked.len(), 2, "the question again");
    assert!(!link.detached() && !told_to_end(&link));
}

#[test]
fn confirm_close_always_still_asks_in_an_idle_session_window() {
    let link = FakeLink::default();
    let mut c = config(OnClose::Ask);
    c.tabs.confirm_close = ConfirmClose::Always;
    let (mut w, mut host) = session_window_running(&link, c, Some(false), None);
    assert!(!w.close_requested(&mut host));
    assert_eq!(host.asked.len(), 1);
    assert!(!link.detached());
}

#[test]
fn the_stored_answers_act_on_an_idle_session_too() {
    // Broken, a stored Close would leave an idle session running, and the
    // person who chose "Close without asking" would find it later.
    let link = FakeLink::default();
    let (mut w, mut host) =
        session_window_running(&link, config(OnClose::Detach), Some(false), None);
    assert!(w.close_requested(&mut host));
    assert!(link.detached() && !told_to_end(&link) && host.asked.is_empty());
    // A stored Close ends it, also under `tabs.confirm_close = "always"`.
    for confirm in [ConfirmClose::Running, ConfirmClose::Always] {
        let link = FakeLink::default();
        let mut c = config(OnClose::Close);
        c.tabs.confirm_close = confirm;
        let (mut w, mut host) = session_window_running(&link, c, Some(false), None);
        assert!(!w.close_requested(&mut host), "{confirm:?}");
        assert!(told_to_end(&link), "{confirm:?}");
        assert!(host.asked.is_empty() && host.confirms.is_empty());
        ended(&mut w, &mut host, &link);
        assert!(host.closed);
    }
}

#[test]
fn the_close_setting_ends_a_session_whose_facts_are_not_known() {
    // No facts of a pane yet, and facts that cannot tell: it may run.
    for running in [None, Some(None)] {
        let link = FakeLink::default();
        let (mut w, mut host) = match running {
            None => {
                let (mut w, mut host) = window_with(config(OnClose::Close), &link);
                let (l, _, _) = split_layout();
                link.push(layout_update(l, 1));
                w.on_wake(&mut host, Instant::now());
                host.close_dialog = true;
                (w, host)
            }
            Some(r) => session_window_running(&link, config(OnClose::Close), r, None),
        };
        assert!(!w.close_requested(&mut host), "{running:?}");
        assert!(told_to_end(&link) && host.asked.is_empty(), "{running:?}");
    }
    // A command runs in an integrated shell: something runs.
    let link = FakeLink::default();
    let (mut w, mut host) =
        session_window_running(&link, config(OnClose::Close), Some(false), Some(5));
    assert!(!w.close_requested(&mut host));
    assert!(told_to_end(&link) && host.asked.is_empty());
}

#[test]
fn a_session_this_window_cannot_end_is_let_go_without_a_question() {
    // Attached read-only.
    let link = FakeLink::default();
    link.with(|s| {
        s.info = Some(info(
            Role::ReadOnly,
            ViewMode::Follow,
            ConnectionState::Connected { screen_mode: false },
        ));
    });
    let (mut w, mut host) = session_window_on(&link, config(OnClose::Ask));
    assert!(w.close_requested(&mut host));
    assert!(host.asked.is_empty() && link.detached() && !told_to_end(&link));
    // The same with the setting that ends sessions.
    let link = FakeLink::default();
    link.with(|s| {
        s.info = Some(info(
            Role::ReadOnly,
            ViewMode::Follow,
            ConnectionState::Connected { screen_mode: false },
        ));
    });
    let (mut w, mut host) = session_window_on(&link, config(OnClose::Close));
    assert!(w.close_requested(&mut host));
    assert!(link.detached() && !told_to_end(&link));
    // Attached read-write on a connection that is no admin's: ending the
    // session is not this window's to do, with either setting.
    for policy in [OnClose::Ask, OnClose::Close] {
        let link = FakeLink::default();
        link.with(|s| s.no_admin = true);
        let (mut w, mut host) = session_window_on(&link, config(policy));
        assert!(w.close_requested(&mut host));
        assert!(host.asked.is_empty() && link.detached() && !told_to_end(&link));
    }
    // A session that already ended.
    let (mut w, mut host, link) = session_window(OnClose::Ask);
    ended(&mut w, &mut host, &link);
    assert!(!host.closed, "an ended session's window stays to be read");
    assert!(w.close_requested(&mut host));
    assert!(host.asked.is_empty());
}

#[test]
fn a_session_on_another_host_names_the_host_in_the_command() {
    let link = FakeLink::default();
    link.with(|s| {
        let mut i = info(
            Role::ReadWrite,
            ViewMode::Follow,
            ConnectionState::Connected { screen_mode: false },
        );
        i.alias = Some("farbox".into());
        s.info = Some(i);
    });
    let (mut w, mut host) = session_window_on(&link, config(OnClose::Ask));
    assert!(!w.close_requested(&mut host));
    let detail = &host.asked[0].1.detail;
    assert!(
        detail.contains(&format!("run {BIN} attach -H farbox -t work,")),
        "{detail}"
    );
}

#[test]
fn do_not_ask_again_stores_the_answer_and_the_next_window_does_not_ask() {
    for (choice, line, policy) in [
        (
            CloseChoice::Detach,
            "on_close = \"detach\"",
            OnClose::Detach,
        ),
        (CloseChoice::Close, "on_close = \"close\"", OnClose::Close),
    ] {
        let dir = Scratch::new();
        let (mut w, mut host, link) = session_window(OnClose::Ask);
        let sources = user_file(&w, &dir.0);
        assert!(!w.close_requested(&mut host));
        answer(&mut w, &mut host, choice, true);
        assert_eq!(saved(&sources), line);
        let text = std::fs::read_to_string(sources.user.as_ref().unwrap()).unwrap();
        // Every line that was there is still a line, in order (the file
        // also gained, as comments, the settings it did not mention).
        let mut lines = text.lines();
        assert!(
            FILE.lines().all(|l| lines.any(|m| m == l)),
            "what was there stays: {text}"
        );
        assert!(text.contains("\n[keybinds]\n"), "{text}");
        assert!(text.contains("[sessions]"), "{text}");
        assert_eq!(w.config().sessions.on_close, policy);
        // The answer was also carried out.
        if choice == CloseChoice::Detach {
            assert!(host.closed && link.detached());
        } else {
            assert!(told_to_end(&link));
        }
        // A window that starts from the file does not ask.
        let loaded = crabitty_config::load(&sources).expect("the file loads");
        assert_eq!(loaded.config.sessions.on_close, policy);
        let link = FakeLink::default();
        let (mut w, mut host) = session_window_on(&link, loaded.config);
        let closes_now = w.close_requested(&mut host);
        assert!(host.asked.is_empty() && host.confirms.is_empty());
        assert_eq!(closes_now, choice == CloseChoice::Detach);
        assert_eq!(told_to_end(&link), choice == CloseChoice::Close);
    }
}

#[test]
fn an_answer_that_cannot_be_stored_keeps_the_window_and_says_why() {
    // No config file is known to this window.
    let (mut w, mut host, link) = session_window(OnClose::Ask);
    assert!(!w.close_requested(&mut host));
    answer(&mut w, &mut host, CloseChoice::Close, true);
    assert!(!host.closed && !link.detached() && !told_to_end(&link));
    let banner = w.banner().expect("a banner").to_owned();
    assert!(
        banner.starts_with("Cannot save the choice: ")
            && banner.ends_with(". The window was not closed."),
        "{banner}"
    );
    assert_eq!(w.config().sessions.on_close, OnClose::Ask);
    // Without the tick the same answer works.
    assert!(!w.close_requested(&mut host));
    answer(&mut w, &mut host, CloseChoice::Detach, false);
    assert!(host.closed && link.detached());
}

#[test]
fn quit_goes_to_the_shell_which_has_every_window() {
    let (mut w, mut host, link) = session_window(OnClose::Ask);
    host.can_quit = true;
    w.perform(&mut host, &ActionRef::parse("quit").unwrap())
        .unwrap();
    assert_eq!(host.quits, 1);
    assert!(host.asked.is_empty(), "the shell asks, once for all");
    assert!(!host.closed && !link.detached());
    // A shell that cannot close every window closes this one.
    host.can_quit = false;
    w.perform(&mut host, &ActionRef::parse("quit").unwrap())
        .unwrap();
    assert_eq!(host.quits, 1);
    assert_eq!(host.asked.len(), 1);
    assert!(!host.closed && !link.detached());
}

#[test]
fn a_shell_without_the_question_closes_as_before() {
    let (mut w, mut host, link) = session_window(OnClose::Ask);
    host.close_dialog = false;
    assert!(w.close_requested(&mut host));
    assert!(link.detached() && host.confirms.is_empty());
    // A plain window: the confirmation it always had.
    let mut c = config(OnClose::Ask);
    c.tabs.confirm_close = ConfirmClose::Always;
    let mut w = local_window(c);
    let mut host = TestHost::default();
    assert!(!w.close_requested(&mut host));
    assert_eq!(host.confirms.len(), 1);
    let id = host.confirms[0].0;
    w.answer_prompt(&mut host, id, true);
    assert!(host.closed);
}

// ----------------------------------------------- the list, Close all, parts

/// A daemon for the questions' lists and for Close all: its sessions, and
/// a gate the list waits behind until the test opens it.
struct Lister {
    list: Mutex<Result<Vec<SessionSummary>, String>>,
    gate: Mutex<Option<mpsc::Receiver<()>>>,
    end: Mutex<Result<EndAll, String>>,
    kills: AtomicU32,
}

impl Lister {
    fn new(list: Vec<SessionSummary>) -> Arc<Self> {
        Arc::new(Self {
            list: Mutex::new(Ok(list)),
            gate: Mutex::new(None),
            end: Mutex::new(Ok(EndAll::default())),
            kills: AtomicU32::new(0),
        })
    }

    /// The list waits until the returned sender sends or is dropped.
    fn gated(&self) -> mpsc::Sender<()> {
        let (tx, rx) = mpsc::channel();
        *self.gate.lock().unwrap() = Some(rx);
        tx
    }

    /// Installs it for this test's thread.
    fn install(self: &Arc<Self>) {
        let c: Arc<dyn SessionConnector> = self.clone();
        TEST_CONNECTOR.with(|t| *t.borrow_mut() = Some(c));
    }
}

impl SessionConnector for Lister {
    fn list(&self, _: Option<&str>) -> Result<Vec<SessionInfo>, String> {
        Ok(Vec::new())
    }
    fn session_summaries(&self, _: Option<&str>) -> Result<Vec<SessionSummary>, String> {
        let gate = self.gate.lock().unwrap().take();
        if let Some(rx) = gate {
            let _ = rx.recv_timeout(std::time::Duration::from_secs(10));
        }
        self.list.lock().unwrap().clone()
    }
    fn kill_all(&self, _: Option<&str>) -> Result<EndAll, String> {
        self.kills.fetch_add(1, Ordering::SeqCst);
        self.end.lock().unwrap().clone()
    }
    fn attach(
        &self,
        _: crate::session::AttachTarget,
        _: Role,
        _: ViewMode,
        _: Arc<dyn crate::Waker>,
    ) -> Result<Box<dyn crate::session::SessionLink>, String> {
        Err("no attach here".into())
    }
}

fn sinfo(id: u64, name: &str, clients: u32, running: bool) -> SessionInfo {
    SessionInfo {
        id: crabitty_session_proto::ids::SessionId(id),
        name: name.into(),
        tabs: 1,
        panes: 1,
        cols: 80,
        rows: 24,
        policy: SizePolicy::default(),
        clients,
        created_ms: 1_000,
        last_attached_ms: None,
        dormant: false,
        tmux: false,
        last_active_ms: None,
        running,
    }
}

fn summary(id: u64, name: &str, clients: u32, programs: &[&str]) -> SessionSummary {
    SessionSummary {
        info: sinfo(id, name, clients, !programs.is_empty()),
        programs: programs.iter().map(|p| (*p).to_owned()).collect(),
        views: None,
    }
}

#[test]
fn the_button_the_window_draws_asks_too() {
    // The X the window draws itself went to a path that let go of the
    // session without a word; broken again, the shell would not be asked.
    let (mut w, mut host, link) = session_window(OnClose::Ask);
    w.request_close(&mut host, CloseTarget::Window);
    assert_eq!(host.asked.len(), 1);
    assert_eq!(host.asked[0].1.title, "Close this window?");
    assert!(!link.detached() && !host.closed && !told_to_end(&link));
}

#[test]
fn the_question_has_three_answers_and_says_the_difference() {
    // Broken, a person could not end every session from the question, or
    // could not read what the answers do.
    let (mut w, mut host, _link) = session_window(OnClose::Ask);
    assert!(!w.close_requested(&mut host));
    let p = &host.asked[0].1;
    assert_eq!(
        (p.detach.as_str(), p.close.as_str(), p.close_all.as_deref()),
        ("Detach", "Close", Some("Close all"))
    );
    assert_eq!(p.difference_label, "What is the difference?");
    for part in [
        "Detach keeps the session and its programs running in the background",
        "through the overview",
        "Close ends this session and its programs.",
        "Close all ends every session and closes every window.",
    ] {
        assert!(p.difference.contains(part), "{}", p.difference);
    }
    // Without a way to the daemon the list is empty, not "looking".
    assert_eq!(p.others, Some(SessionList::Listed(Vec::new())));
}

#[test]
fn the_list_of_other_sessions_arrives_after_the_dialog_opened() {
    // Broken, the dialog would wait for the daemon (up to seconds) before
    // it shows, or would never show the list.
    let lister = Lister::new(vec![
        summary(1, "work", 1, &[]),
        summary(2, "build", 0, &["cargo", "rustc"]),
        summary(3, "notes", 2, &[]),
    ]);
    let open = lister.gated();
    lister.install();
    let (mut w, mut host, _link) = session_window(OnClose::Ask);
    assert!(!w.close_requested(&mut host));
    assert_eq!(host.asked.len(), 1, "the dialog is there at once");
    assert_eq!(host.asked[0].1.others, Some(SessionList::Looking));
    assert_eq!(
        SessionList::Looking.text(),
        "Looking for other sessions\u{2026}"
    );
    assert!(host.close_updates.is_empty());
    drop(open);
    w.settle_close_lists(&mut host);
    let (id, p) = host.close_updates.last().expect("the list came").clone();
    assert_eq!(id, host.asked[0].0, "into the open dialog");
    let Some(SessionList::Listed(lines)) = &p.others else {
        panic!("{:?}", p.others)
    };
    // This window's own session is not another.
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(lines[0].text(), "build: runs cargo, rustc, detached");
    assert_eq!(
        lines[1].text(),
        "notes: nothing is running, attached in 2 places"
    );
    // The answer still works on the updated question.
    answer(&mut w, &mut host, CloseChoice::Cancel, false);
    assert!(!host.closed);
}

#[test]
fn no_other_session_is_said_in_words() {
    // Broken, an empty list would show as an empty box.
    let lister = Lister::new(vec![summary(1, "work", 1, &[])]);
    lister.install();
    let (mut w, mut host, _link) = session_window(OnClose::Ask);
    assert!(!w.close_requested(&mut host));
    w.settle_close_lists(&mut host);
    let p = &host.close_updates.last().expect("the list").1;
    assert_eq!(
        p.others.as_ref().map(SessionList::text).as_deref(),
        Some("No other session is running.")
    );
    // A list that fails says why.
    let lister = Lister::new(Vec::new());
    *lister.list.lock().unwrap() = Err("the daemon did not answer".into());
    lister.install();
    let (mut w, mut host, _link) = session_window(OnClose::Ask);
    assert!(!w.close_requested(&mut host));
    w.settle_close_lists(&mut host);
    let p = &host.close_updates.last().expect("the list").1;
    assert_eq!(
        p.others.as_ref().map(SessionList::text).as_deref(),
        Some("The other sessions could not be listed: the daemon did not answer.")
    );
}

#[test]
fn a_shell_whose_dialogs_cannot_change_waits_a_moment_for_the_list() {
    // Broken, such a shell would show "Looking…" for good.
    let lister = Lister::new(vec![summary(2, "build", 0, &[])]);
    let open = lister.gated();
    lister.install();
    let (mut w, mut host, _link) = session_window(OnClose::Ask);
    host.fixed_dialogs = true;
    assert!(!w.close_requested(&mut host));
    assert!(host.asked.is_empty(), "it waits for the list");
    // A second request while it waits asks nothing new.
    assert!(!w.close_requested(&mut host));
    drop(open);
    w.settle_close_lists(&mut host);
    assert_eq!(host.asked.len(), 1);
    let Some(SessionList::Listed(lines)) = &host.asked[0].1.others else {
        panic!("{:?}", host.asked[0].1.others)
    };
    assert_eq!(lines.len(), 1);
}

#[test]
fn do_not_ask_again_never_stores_close_all() {
    // Broken, ticking the box with Close all would store an answer that
    // ends every session at the next close.
    let dir = Scratch::new();
    let (mut w, mut host, link) = session_window(OnClose::Ask);
    let sources = user_file(&w, &dir.0);
    host.all_dialog = true;
    assert!(!w.close_requested(&mut host));
    answer(&mut w, &mut host, CloseChoice::CloseAll, true);
    assert_eq!(saved(&sources), "", "nothing stored");
    assert_eq!(w.config().sessions.on_close, OnClose::Ask);
    assert_eq!(host.all_asked.len(), 1, "the confirmation of its own");
    assert!(!host.closed && !link.detached() && !told_to_end(&link));
    assert!(w.remember_close(&mut host, CloseChoice::CloseAll));
    assert_eq!(saved(&sources), "");
}

#[test]
fn close_all_asks_with_a_tick_and_cancel_as_the_safe_answer() {
    // Broken, everything could be ended by one click, or the button would
    // name no number.
    let lister = Lister::new(vec![
        summary(1, "work", 1, &["vim"]),
        summary(2, "build", 0, &["cargo"]),
    ]);
    let open = lister.gated();
    lister.install();
    let (mut w, mut host, link) = session_window(OnClose::Ask);
    host.all_dialog = true;
    w.perform(&mut host, &ActionRef::parse("session_end_all").unwrap())
        .unwrap();
    let (id, p) = host.all_asked.last().expect("asked").clone();
    assert_eq!(p.title, "End all sessions?");
    assert_eq!(p.ending, SessionList::Looking);
    assert_eq!(p.count, None);
    assert!(!p.may_accept(true), "nothing to end is known yet");
    assert_eq!(p.cancel, "Cancel");
    assert!(
        p.kept
            .iter()
            .any(|k| k == "Sessions on other computers that no window here shows are not touched."),
        "{:?}",
        p.kept
    );
    drop(open);
    w.settle_close_lists(&mut host);
    let (uid, p) = host.all_updates.last().expect("the list").clone();
    assert_eq!(uid, id);
    assert_eq!(p.count, Some(2));
    assert_eq!(
        p.tick,
        "I understand that 2 sessions and what runs in them will end"
    );
    assert_eq!(p.accept, "End all 2 sessions");
    assert!(!p.may_accept(false) && p.may_accept(true));
    assert!(
        p.body().contains("build: runs cargo, detached"),
        "{}",
        p.body()
    );
    // Cancel ends nothing.
    w.answer_close_all(&mut host, id, false);
    assert_eq!(lister.kills.load(Ordering::SeqCst), 0);
    assert!(!host.closed && !told_to_end(&link) && host.closed_all == 0);
}

#[test]
fn close_all_ends_the_daemons_sessions_then_closes_every_window() {
    // Broken, the sessions would stay behind, or only this window would
    // close.
    let lister = Lister::new(vec![summary(2, "build", 0, &[])]);
    *lister.end.lock().unwrap() = Ok(EndAll {
        ended: vec![sinfo(2, "build", 0, false)],
        ..EndAll::default()
    });
    lister.install();
    let (mut w, mut host, _link) = session_window(OnClose::Ask);
    host.all_dialog = true;
    host.can_close_all = true;
    assert!(!w.close_requested(&mut host));
    answer(&mut w, &mut host, CloseChoice::CloseAll, false);
    w.settle_close_lists(&mut host);
    let id = host.all_asked.last().expect("asked").0;
    w.answer_close_all(&mut host, id, true);
    assert_eq!(w.banner(), Some("Ending every session\u{2026}"));
    w.settle_close_lists(&mut host);
    assert_eq!(lister.kills.load(Ordering::SeqCst), 1);
    assert_eq!(host.closed_all, 1, "every window closes");
    assert!(host.confirms.is_empty(), "nothing to report");
    // A shell that cannot close every window: this one ends its session.
    let lister = Lister::new(Vec::new());
    lister.install();
    let (mut w, mut host, link) = session_window(OnClose::Ask);
    host.all_dialog = true;
    w.perform(&mut host, &ActionRef::parse("session_end_all").unwrap())
        .unwrap();
    w.settle_close_lists(&mut host);
    let id = host.all_asked.last().expect("asked").0;
    w.answer_close_all(&mut host, id, true);
    w.settle_close_lists(&mut host);
    assert!(told_to_end(&link));
    ended(&mut w, &mut host, &link);
    assert!(host.closed);
}

#[test]
fn what_close_all_could_not_end_is_said_in_one_dialog() {
    // Broken, a refused session would be left running with no word, or
    // every window would close over the reason.
    let lister = Lister::new(vec![
        summary(2, "build", 0, &[]),
        summary(3, "theirs", 1, &[]),
    ]);
    *lister.end.lock().unwrap() = Ok(EndAll {
        ended: vec![sinfo(2, "build", 0, false)],
        refused: vec![(
            sinfo(3, "theirs", 1, false),
            "only the owner can end it.".into(),
        )],
        appeared: vec![sinfo(4, "late", 0, false)],
    });
    lister.install();
    let (mut w, mut host, _link) = session_window(OnClose::Ask);
    host.all_dialog = true;
    host.can_close_all = true;
    w.end_all_sessions(&mut host);
    w.settle_close_lists(&mut host);
    let id = host.all_asked.last().expect("asked").0;
    w.answer_close_all(&mut host, id, true);
    w.settle_close_lists(&mut host);
    assert_eq!(host.closed_all, 0, "not before the person has read it");
    let (cid, r) = host.confirms.last().expect("one dialog").clone();
    assert_eq!(r.title, "Some sessions are still running");
    assert!(
        r.detail.contains("theirs: only the owner can end it."),
        "{}",
        r.detail
    );
    assert!(
        r.detail.contains(
            "late: it was started while the others were being ended, so it was left running."
        ),
        "{}",
        r.detail
    );
    assert_eq!(r.accept, "Close all windows");
    w.answer_prompt(&mut host, cid, true);
    assert_eq!(host.closed_all, 1);
}

#[test]
fn close_all_counts_a_session_on_another_host_that_a_window_shows() {
    // Broken, the session of a window on another computer would not be
    // named, or would be left running when every window closes.
    let lister = Lister::new(vec![summary(2, "build", 0, &[])]);
    lister.install();
    let link = FakeLink::default();
    link.with(|s| {
        let mut i = info(
            Role::ReadWrite,
            ViewMode::Follow,
            ConnectionState::Connected { screen_mode: false },
        );
        i.alias = Some("farbox".into());
        s.info = Some(i);
    });
    let (mut w, mut host) = session_window_on(&link, config(OnClose::Ask));
    host.all_dialog = true;
    w.end_all_sessions(&mut host);
    w.settle_close_lists(&mut host);
    let p = &host.all_updates.last().expect("the list").1;
    assert_eq!(p.count, Some(2), "build here and work on farbox");
    let Some(lines) = (match &p.ending {
        SessionList::Listed(l) => Some(l),
        _ => None,
    }) else {
        panic!("{:?}", p.ending)
    };
    assert!(
        lines
            .iter()
            .any(|l| l.name == "work on farbox" && l.place == "open in a window here"),
        "{lines:?}"
    );
    // Its window ends it when every window closes.
    w.close_for_end_all(&mut host);
    assert!(told_to_end(&link));
}

#[test]
fn close_all_without_its_confirmation_ends_nothing() {
    // Broken, a shell without the second dialog would end every session
    // without the special confirmation.
    let lister = Lister::new(vec![summary(2, "build", 0, &[])]);
    lister.install();
    let (mut w, mut host, link) = session_window(OnClose::Ask);
    w.perform(&mut host, &ActionRef::parse("session_end_all").unwrap())
        .unwrap();
    w.settle_close_lists(&mut host);
    assert_eq!(
        w.banner(),
        Some("This window cannot ask before it ends every session, so nothing was ended.")
    );
    assert_eq!(lister.kills.load(Ordering::SeqCst), 0);
    assert!(!told_to_end(&link) && !host.closed);
}

/// A session window of two tabs: the first with panes `a` and `b`, the
/// second with one pane. No facts: whether something runs is not known.
fn two_tab_window(c: Config) -> (TerminalWindow, TestHost, FakeLink) {
    let link = FakeLink::default();
    let (mut w, mut host) = window_with(c, &link);
    let (mut l, _, _) = split_layout();
    let running = |_: PaneId| None;
    let jobs = |_: PaneId| None;
    let ctx = crate::session_layout::IntentCtx {
        cols: 80,
        rows: 24,
        now_ms: 0,
        program_running: &running,
        jobs: &jobs,
    };
    l.apply(
        &Intent::NewTab(crabitty_session_proto::intent::Launch {
            profile: None,
            cwd: None,
            argv: None,
        }),
        &ctx,
    )
    .expect("a tab");
    link.push(layout_update(l, 1));
    w.on_wake(&mut host, Instant::now());
    host.close_dialog = true;
    (w, host, link)
}

#[test]
fn a_pane_of_a_session_window_detaches_as_a_session_of_its_own() {
    // Broken, the pane would close (its program ending) or the whole
    // window would detach.
    let (mut w, mut host, link) = session_window(OnClose::Ask);
    let pane = w.focused_pane();
    w.perform(&mut host, &ActionRef::parse("detach_pane").unwrap())
        .unwrap();
    let breaks = link.with(|s| s.pane_breaks.clone());
    assert_eq!(breaks, vec![(pane, None, true)], "a taken name moves on");
    assert!(host.asked.is_empty() && !host.closed && !link.detached());
    assert!(host.windows.is_empty(), "no window opens for it");
    link.push(SessionUpdate::MovedIn {
        call: 1,
        outcome: crabitty_session_proto::move_in::MoveOutcome::Done {
            session: crabitty_session_proto::ids::SessionId(7),
            name: "api".into(),
            tabs: Vec::new(),
            panes: Vec::new(),
            source_ended: false,
        },
    });
    w.on_wake(&mut host, Instant::now());
    assert_eq!(
        w.toast(),
        Some("Detached as 'api'. Find it in the overview.")
    );
    assert_eq!(w.last_detached(), Some(("api", None)));
    // "Go there": a window attached to it.
    assert!(w.go_to_detached(&mut host));
    let req = host.windows.last().expect("a window").clone();
    assert_eq!(req.session.and_then(|s| s.session).as_deref(), Some("api"));
    // A refusal is said.
    w.perform(&mut host, &ActionRef::parse("detach_pane").unwrap())
        .unwrap();
    link.push(SessionUpdate::MovedIn {
        call: 2,
        outcome: crabitty_session_proto::move_in::MoveOutcome::Refused {
            code: crabitty_session_proto::msg::ErrorCode::Invalid,
            text: "this pane cannot be moved".into(),
        },
    });
    w.on_wake(&mut host, Instant::now());
    assert_eq!(
        w.banner(),
        Some("The pane could not be detached: this pane cannot be moved.")
    );
    // An older daemon.
    link.with(|s| s.no_break = true);
    w.perform(&mut host, &ActionRef::parse("detach_pane").unwrap())
        .unwrap();
    assert_eq!(
        w.banner(),
        Some(
            format!(
                "The session daemon is older and cannot detach a pane. Update it with `{} \
                 sessiond --upgrade`; your sessions keep running.",
                crabitty_brand::BINARY_NAME
            )
            .as_str()
        )
    );
}

#[test]
fn a_tab_of_a_session_window_detaches_without_a_window() {
    // Broken, a new window would open for the tab, as moving it to a new
    // window does.
    let (mut w, mut host, link) = two_tab_window(config(OnClose::Ask));
    let tab = w.active_tab();
    w.perform(&mut host, &ActionRef::parse("detach_tab").unwrap())
        .unwrap();
    assert_eq!(link.with(|s| s.breaks.clone()), vec![tab]);
    link.push(SessionUpdate::TabBroken {
        tab,
        result: Ok(crate::session::BrokenTab {
            session: crabitty_session_proto::ids::SessionId(8),
            name: "docs-1".into(),
        }),
    });
    w.on_wake(&mut host, Instant::now());
    assert!(host.windows.is_empty(), "no window for it");
    assert_eq!(
        w.toast(),
        Some("Detached as 'docs-1'. Find it in the overview.")
    );
    // Moving a tab to a new window still opens one.
    w.perform(
        &mut host,
        &ActionRef::parse("move_tab_to_new_window").unwrap(),
    )
    .unwrap();
    let moved = w.active_tab();
    link.push(SessionUpdate::TabBroken {
        tab: moved,
        result: Ok(crate::session::BrokenTab {
            session: crabitty_session_proto::ids::SessionId(9),
            name: "more".into(),
        }),
    });
    w.on_wake(&mut host, Instant::now());
    assert_eq!(host.windows.len(), 1);
}

#[test]
fn closing_a_busy_tab_of_a_session_window_asks_detach_or_close() {
    // Broken, the tab would only offer the daemon's yes or no, with no way
    // to keep what runs.
    let (mut w, mut host, link) = two_tab_window(config(OnClose::Ask));
    let tab = w.active_tab();
    w.perform(&mut host, &ActionRef::parse("close_tab").unwrap())
        .unwrap();
    assert_eq!(host.asked.len(), 1);
    assert_eq!(host.asked[0].1.title, "Close this tab?");
    assert!(link.intents().is_empty(), "nothing sent before the answer");
    // Detach breaks it out.
    answer(&mut w, &mut host, CloseChoice::Detach, false);
    assert_eq!(link.with(|s| s.breaks.clone()), vec![tab]);
    // Close ends it, as agreed: the daemon asks nothing more.
    w.perform(&mut host, &ActionRef::parse("close_tab").unwrap())
        .unwrap();
    answer(&mut w, &mut host, CloseChoice::Close, false);
    assert_eq!(
        link.intents().last(),
        Some(&Intent::CloseTab {
            tab: crabitty_session_proto::ids::TabId(tab.0),
            confirmed: true
        })
    );
}

#[test]
fn the_last_tab_of_a_session_window_goes_to_the_windows_question() {
    // Broken, closing the last tab would end the session, silently when
    // idle, while closing the window would not.
    let link = FakeLink::default();
    let (mut w, mut host) = session_window_running(&link, config(OnClose::Ask), Some(false), None);
    w.perform(&mut host, &ActionRef::parse("close_tab").unwrap())
        .unwrap();
    assert_eq!(host.asked.len(), 1);
    assert_eq!(host.asked[0].1.title, "Close this window?");
    assert_eq!(host.asked[0].1.close_all.as_deref(), Some("Close all"));
    assert!(!told_to_end(&link) && link.intents().is_empty());
    // The tab's X too.
    let tab = w.active_tab();
    w.request_close(&mut host, CloseTarget::Tab(tab));
    assert_eq!(host.asked.len(), 1, "the question is already open");
    // Detaching the last tab is the window's Detach.
    answer(&mut w, &mut host, CloseChoice::Cancel, false);
    w.perform(&mut host, &ActionRef::parse("detach_tab").unwrap())
        .unwrap();
    assert!(link.detached() && host.closed);
    // The session stays the person's (this window asked for it by name,
    // and the first reason is the one kept).
    assert!(w.session_kept().is_some());
}

#[test]
fn a_read_only_window_cannot_detach_a_pane_and_says_why() {
    // Broken, the request would go to the daemon, which refuses it with
    // less to say.
    let link = FakeLink::default();
    link.with(|s| {
        s.info = Some(info(
            Role::ReadOnly,
            ViewMode::Follow,
            ConnectionState::Connected { screen_mode: false },
        ));
    });
    let (mut w, mut host) = session_window_on(&link, config(OnClose::Ask));
    w.perform(&mut host, &ActionRef::parse("detach_pane").unwrap())
        .unwrap();
    assert!(link.with(|s| s.pane_breaks.is_empty()));
    assert_eq!(
        w.banner(),
        Some("This window is attached read-only, so this pane cannot be detached.")
    );
}

#[test]
fn closing_an_idle_pane_asks_nothing() {
    // Broken, every closed pane would ask, also with nothing running.
    let link = FakeLink::default();
    let (mut w, mut host) = session_window_running(&link, config(OnClose::Ask), Some(false), None);
    w.perform(&mut host, &ActionRef::parse("close_pane").unwrap())
        .unwrap();
    assert!(host.asked.is_empty());
    assert!(matches!(
        link.intents().last(),
        Some(Intent::ClosePane {
            confirmed: false,
            ..
        })
    ));
}

// ----------------------------------- plain windows that cannot be detached

#[test]
fn a_window_that_cannot_be_handed_over_asks_without_detach() {
    // Its pane is not a local program: nothing could be handed over. The
    // question still comes, with Close and Close all, and says why there
    // is no Detach; a stored Close ends without a question. Broken, the
    // person would get a yes or no that cannot end every session, or a
    // Detach that cannot work.
    for policy in [OnClose::Ask, OnClose::Detach] {
        let mut c = config(policy);
        c.tabs.confirm_close = ConfirmClose::Always;
        let mut w = local_window(c);
        let mut host = TestHost::asking();
        assert!(!w.close_requested(&mut host), "{policy:?}");
        assert!(host.confirms.is_empty(), "{policy:?}");
        assert_eq!(host.asked.len(), 1, "{policy:?}");
        let p = host.asked[0].1.clone();
        assert_eq!(p.title, "Close this window?");
        let why = p.no_detach.clone().expect("says why there is no Detach");
        assert!(why.starts_with("This window cannot be detached: "), "{why}");
        assert_eq!(p.name, None, "no name field without Detach");
        assert_eq!(p.close_all.as_deref(), Some("Close all"));
        // Detach is not an answer here.
        answer(&mut w, &mut host, CloseChoice::Detach, false);
        assert!(!host.closed);
        // Close.
        assert!(!w.close_requested(&mut host));
        answer(&mut w, &mut host, CloseChoice::Close, false);
        assert!(host.closed);
        // Without the confirmation the window just closes.
        let mut c = config(policy);
        c.tabs.confirm_close = ConfirmClose::Never;
        let mut w = local_window(c);
        let mut host = TestHost::asking();
        assert!(w.close_requested(&mut host));
        assert!(host.asked.is_empty() && host.confirms.is_empty());
    }
    let mut c = config(OnClose::Close);
    c.tabs.confirm_close = ConfirmClose::Always;
    let mut w = local_window(c);
    let mut host = TestHost::asking();
    assert!(w.close_requested(&mut host), "a stored Close asks nothing");
    assert!(host.asked.is_empty() && host.confirms.is_empty());
}

// ------------------------------------------------------------- the texts

fn state(step: Step, session: bool, detaches: bool, live: bool, name: &str) -> CloseState {
    CloseState {
        step,
        session,
        detaches,
        live,
        name: name.into(),
        attach: format!("{BIN} attach -t {name}"),
        running: false,
        parked: Vec::new(),
        confirm: None,
        idle_end: false,
        refusal: None,
    }
}

#[test]
fn one_plain_window_is_told_its_session_name_and_what_runs() {
    let mut s = state(Step::Ask, false, true, true, "default-3");
    let p = prompt(std::slice::from_ref(&s), false);
    assert_eq!(p.title, "Close this window?");
    assert_eq!(p.name, None, "no field");
    assert_eq!(
        p.detail,
        format!(
            "Detach keeps this window's programs running in a session named default-3. To \
             come back, run {BIN} attach -t default-3, or choose Sessions\u{2026} in the \
             new-tab menu. Close ends the programs."
        )
    );
    // With the name field the text points at it.
    let p = prompt(std::slice::from_ref(&s), true);
    assert_eq!(p.name.as_deref(), Some("default-3"));
    assert_eq!(p.name_label, "Session name");
    assert_eq!(
        p.name_rule,
        "A session name is 1 to 64 letters, digits, '.', '_' or '-'."
    );
    assert_eq!(
        p.detail,
        format!(
            "Detach keeps this window's programs running in a session with the name below. If \
             that name is taken, a number is added to it. To come back, run {BIN} attach -t \
             NAME, or choose Sessions\u{2026} in the new-tab menu. Close ends the programs."
        )
    );
    // Quitting with this one window: the same question without the field.
    let QuitPlan::Ask(q) = quit_plan(std::slice::from_ref(&s)) else {
        panic!("a question")
    };
    assert_eq!(q.name, None);
    assert!(
        q.detail.contains("in a session named default-3."),
        "{}",
        q.detail
    );
    s.running = true;
    s.parked = vec!["make".into(), "top".into()];
    let p = prompt(&[s], false);
    assert!(
        p.detail.starts_with(
            "A program is still running in this window. 2 parked tasks are still running: \
             \"make\", \"top\". Detach keeps"
        ),
        "{}",
        p.detail
    );
}

#[test]
fn several_windows_get_one_text() {
    let mut a = state(Step::Ask, false, true, true, "default-1");
    a.running = true;
    let b = state(Step::Ask, false, true, true, "notes");
    let c = state(Step::Ask, true, true, false, "work");
    let QuitPlan::Ask(p) = quit_plan(&[a.clone(), b.clone(), c]) else {
        panic!("a question")
    };
    assert_eq!(p.title, "Close all 3 windows?");
    assert_eq!(
        p.detail,
        format!(
            "A program is still running in 1 of these windows. Detach keeps the programs \
             running in the sessions: \"default-1\", \"notes\", \"work\". To come back, run \
             {BIN} attach -t NAME, or choose Sessions\u{2026} in the new-tab menu. Close ends \
             the programs and the sessions that these windows show."
        )
    );
    // A window that cannot be detached is counted, and more than three
    // names are cut short.
    let stuck = state(Step::End, false, false, true, "default-9");
    let d = state(Step::Ask, false, true, true, "four");
    let e = state(Step::Ask, false, true, true, "five");
    let QuitPlan::Ask(p) = quit_plan(&[a.clone(), b.clone(), stuck.clone(), d, e]) else {
        panic!("a question")
    };
    assert_eq!(p.title, "Close all 5 windows?");
    assert!(
        p.detail
            .contains("in the sessions: \"default-1\", \"notes\", \"four\" and 1 more. "),
        "{}",
        p.detail
    );
    assert!(
        p.detail.ends_with(
            "Close ends the programs. 1 window cannot be detached: its programs end either way."
        ),
        "{}",
        p.detail
    );
    // One window that asks among others that do not: one name.
    let quiet = state(Step::HandOver, false, true, true, "quiet");
    let QuitPlan::Ask(p) = quit_plan(&[b, stuck]) else {
        panic!("a question")
    };
    assert!(
        p.detail
            .starts_with("Detach keeps the programs running in the session: \"notes\". "),
        "{}",
        p.detail
    );
    // Nothing asks.
    assert_eq!(quit_plan(&[quiet.clone(), quiet]), QuitPlan::Close);
    assert_eq!(quit_plan(&[]), QuitPlan::Close);
}

#[test]
fn windows_with_nothing_running_are_left_out_of_the_question() {
    let mut busy = state(Step::Ask, false, true, true, "api");
    busy.running = true;
    let idle = state(Step::End, false, true, true, "default-2");
    let idle_session = state(Step::Leave, true, true, false, "work");
    let QuitPlan::Ask(p) = quit_plan(&[busy.clone(), idle.clone(), idle_session.clone()]) else {
        panic!("a question")
    };
    assert_eq!(p.title, "Close all 3 windows?");
    assert_eq!(p.name, None, "no field when several windows close");
    assert_eq!(
        p.detail,
        format!(
            "A program is still running in 1 of these windows. Detach keeps the programs \
             running in the session: \"api\". To come back, run {BIN} attach -t NAME, or \
             choose Sessions\u{2026} in the new-tab menu. Close ends the programs. The other 2 \
             windows close: nothing runs in the ordinary ones, and the sessions that the others \
             show keep running."
        )
    );
    let ends = |all: &[CloseState], end: &str| {
        let QuitPlan::Ask(p) = quit_plan(all) else {
            panic!("a question")
        };
        assert!(p.detail.ends_with(end), "{}", p.detail);
    };
    ends(
        &[busy.clone(), idle.clone()],
        " Close ends the programs. Nothing runs in the other window: it closes.",
    );
    ends(
        &[busy.clone(), idle.clone(), idle.clone()],
        " Nothing runs in the other 2 windows: they close.",
    );
    // A window that shows a session is never said to be idle: one that
    // may not end its session lets go of it while a program runs.
    ends(
        &[busy.clone(), idle_session.clone()],
        " The other window shows a session: the window closes and the session keeps running.",
    );
    ends(
        &[busy.clone(), idle_session.clone(), idle_session.clone()],
        " The other 2 windows show sessions: the windows close and the sessions keep running.",
    );
    // A window that the answer decides is named, whatever its own step:
    // with a stored detach, a window whose hand-over failed asks, and
    // Close would end the programs of the others too.
    let mut kept = state(Step::HandOver, false, true, true, "docs");
    kept.running = true;
    let moving = state(Step::Wait, false, true, true, "mail");
    let QuitPlan::Ask(p) = quit_plan(&[busy.clone(), kept, moving]) else {
        panic!("a question")
    };
    assert_eq!(
        p.detail,
        format!(
            "A program is still running in 2 of these windows. Detach keeps the programs \
             running in the sessions: \"api\", \"docs\", \"mail\". To come back, run {BIN} attach \
             -t NAME, or choose Sessions\u{2026} in the new-tab menu. Close ends the programs."
        )
    );
    // Nothing runs anywhere: nothing is asked.
    assert_eq!(quit_plan(&[idle, idle_session]), QuitPlan::Close);
}

#[test]
fn windows_that_only_confirm_get_one_confirmation() {
    let own = ConfirmRequest {
        title: "Close this window?".into(),
        detail: "its own".into(),
        accept: "Close".into(),
        destructive: true,
    };
    let mut a = state(Step::Confirm, false, false, true, "default-1");
    a.confirm = Some(own.clone());
    a.running = true;
    // Alone: the window's own confirmation, word for word.
    assert_eq!(
        quit_plan(std::slice::from_ref(&a)),
        QuitPlan::Confirm(own.clone())
    );
    // Two of them.
    let QuitPlan::Confirm(r) = quit_plan(&[a.clone(), a.clone()]) else {
        panic!("a confirmation")
    };
    assert_eq!(r.title, "Close all 2 windows?");
    assert_eq!(
        r.detail,
        "A program is still running in 2 of these windows. Closing these windows ends their \
         programs."
    );
    assert_eq!(r.accept, "Close");
    assert!(r.destructive);
    // With one that detaches without asking.
    let quiet = state(Step::HandOver, false, true, true, "quiet");
    let QuitPlan::Confirm(r) = quit_plan(&[a, quiet]) else {
        panic!("a confirmation")
    };
    assert_eq!(
        r.detail,
        "A program is still running in 1 of these windows. 1 window cannot be detached: \
         closing ends its programs."
    );
}

// ------------------------------------------- plain windows, real programs

#[cfg(target_os = "linux")]
mod handover {
    use std::sync::Arc;
    use std::time::Duration;

    use super::super::super::promote_tests::{
        BUSY, Daemon, Door, ECHO, End, Plan, Rig, TICK, runs,
    };
    use super::*;

    /// A plain window in a shell that has the question; its first pane
    /// runs `scripts[0]`. `ECHO` and `TICK` count as idle, `BUSY` as a
    /// running program.
    fn rig_with(c: Config, plan: Plan, scripts: &[&str]) -> Rig {
        let mut r = Rig::with_config(plan, scripts, c);
        r.host.close_dialog = true;
        if scripts[0] == ECHO || scripts[0] == BUSY {
            // Past its first lines the program ends on a hang-up, as a
            // shell at its prompt does.
            let pane = r.w.focused_pane();
            r.ready(pane, "ready");
        }
        if scripts[0] == BUSY {
            let pane = r.w.focused_pane();
            r.until("the program in the foreground", move |r| {
                r.w.pane_by_id(pane)
                    .is_some_and(|p| p.program_running() == Some(true))
            });
        }
        r
    }

    /// The name a session made from a window of the harness gets: its
    /// folder's last part (the private home, already a valid name).
    fn folder(r: &Rig) -> String {
        r.home
            .0
            .file_name()
            .and_then(|n| n.to_str())
            .expect("a folder name")
            .to_owned()
    }

    fn rig(policy: OnClose, plan: Plan, scripts: &[&str]) -> Rig {
        rig_with(config(policy), plan, scripts)
    }

    fn waiting() -> Plan {
        Plan {
            wait: true,
            ..Plan::default()
        }
    }

    fn close(r: &mut Rig) -> bool {
        r.w.close_requested(&mut r.host)
    }

    /// Answers Detach with `name` in the name field.
    fn detach_as(w: &mut TerminalWindow, host: &mut TestHost, name: &str) {
        let id = host.asked.last().expect("a question").0;
        w.answer_close(
            host,
            id,
            CloseAnswer {
                choice: CloseChoice::Detach,
                remember: false,
                name: Some(name.into()),
            },
        );
    }

    fn reply(r: &mut Rig, choice: CloseChoice, remember: bool) {
        answer(&mut r.w, &mut r.host, choice, remember);
    }

    fn gone(r: &mut Rig, pids: &[u32]) {
        let pids = pids.to_vec();
        r.until("the programs to end", move |_| {
            pids.iter().all(|p| !runs(*p))
        });
    }

    /// The window is gone and its programs run on, untouched.
    fn lives_on(r: Rig, pids: &[u32]) {
        let Rig {
            home, daemon, w, ..
        } = r;
        drop(w);
        std::thread::sleep(Duration::from_millis(200));
        for pid in pids {
            assert!(runs(*pid), "pid {pid} lives on");
        }
        assert!(!home.0.join("hup").exists(), "no hang-up was delivered");
        daemon.seen(|s| assert!(s.ended, "the session was made"));
    }

    #[test]
    fn a_plain_window_where_a_program_runs_asks_and_detach_hands_its_programs_over() {
        let mut r = rig(OnClose::Ask, Plan::default(), &[BUSY]);
        let pids = r.pids();
        let name = folder(&r);
        assert!(!close(&mut r));
        assert_eq!(r.host.asked.len(), 1);
        assert!(r.host.confirms.is_empty(), "one question, not two");
        let p = r.host.asked[0].1.clone();
        assert_eq!(p.title, "Close this window?");
        assert_eq!(
            p.name.as_deref(),
            Some(name.as_str()),
            "named after the folder"
        );
        assert!(
            p.detail.starts_with(
                "A program is still running in this window. Detach keeps this window's programs \
                 running in a session with the name below."
            ),
            "{}",
            p.detail
        );
        assert!(!r.w.handover_active() && !r.host.closed);
        assert_eq!(
            r.daemon.seen(|s| s.connects),
            0,
            "nothing before the answer"
        );
        reply(&mut r, CloseChoice::Detach, false);
        assert!(r.w.handover_active());
        r.until("the window to close", |r| r.host.closed);
        r.daemon.seen(|s| {
            assert_eq!(s.connects, 1);
            assert_eq!(s.reserves[0].name, name);
        });
        lives_on(r, &pids);
    }

    #[test]
    fn close_on_a_plain_window_ends_its_programs() {
        let mut r = rig(OnClose::Ask, Plan::default(), &[BUSY, TICK]);
        r.run("new_tab").expect("a tab");
        let pids = r.pids();
        assert_eq!(pids.len(), 2);
        r.run("close_window").expect("asks");
        assert_eq!(r.host.asked.len(), 1);
        assert!(!r.host.closed);
        reply(&mut r, CloseChoice::Close, false);
        assert!(r.host.closed);
        assert_eq!(r.daemon.seen(|s| s.connects), 0, "nothing is handed over");
        gone(&mut r, &pids);
    }

    #[test]
    fn cancel_on_a_plain_window_changes_nothing() {
        let mut r = rig(OnClose::Ask, Plan::default(), &[BUSY]);
        let pane = r.w.focused_pane();
        let pids = r.pids();
        assert!(!close(&mut r));
        reply(&mut r, CloseChoice::Cancel, false);
        assert!(!r.host.closed && !r.w.handover_active());
        assert_eq!(r.daemon.seen(|s| s.connects), 0);
        r.type_text("still here");
        r.until("the typed keys", |r| r.text(pane).contains("still here"));
        assert!(runs(pids[0]));
        assert_eq!(r.w.banner(), None);
        // The next request asks again.
        assert!(!close(&mut r));
        assert_eq!(r.host.asked.len(), 2);
    }

    #[test]
    fn a_detach_that_fails_keeps_the_window_and_says_why() {
        let mut r = rig(
            OnClose::Ask,
            Plan {
                limits: true,
                ..Plan::default()
            },
            &[BUSY],
        );
        let pane = r.w.focused_pane();
        let pids = r.pids();
        assert!(!close(&mut r));
        reply(&mut r, CloseChoice::Detach, false);
        r.settled();
        assert_eq!(r.w.banner(), Some("There are too many sessions."));
        assert!(!r.host.closed && !r.w.is_session());
        assert_eq!(r.pids(), pids);
        r.type_text("as before");
        r.until("the typed keys", |r| r.text(pane).contains("as before"));
        // And the question comes again.
        r.daemon.plan(|p| *p = Plan::default());
        assert!(!close(&mut r));
        assert_eq!(r.host.asked.len(), 2);
        reply(&mut r, CloseChoice::Detach, false);
        r.until("the window to close", |r| r.host.closed);
        lives_on(r, &pids);
    }

    #[test]
    fn do_not_ask_again_with_detach_is_stored_and_the_next_close_does_not_ask() {
        let mut r = rig(
            OnClose::Ask,
            Plan {
                limits: true,
                ..Plan::default()
            },
            &[BUSY],
        );
        let sources = user_file(&r.w, &r.home.0.join("config"));
        let pids = r.pids();
        assert!(!close(&mut r));
        reply(&mut r, CloseChoice::Detach, true);
        assert_eq!(saved(&sources), "on_close = \"detach\"");
        assert_eq!(r.w.config().sessions.on_close, OnClose::Detach);
        // This hand-over fails: the window stays, with the reason.
        r.settled();
        assert_eq!(r.w.banner(), Some("There are too many sessions."));
        assert!(!r.host.closed);
        // The next close asks nothing and detaches.
        r.daemon.plan(|p| *p = Plan::default());
        assert!(!close(&mut r));
        assert_eq!(r.host.asked.len(), 1, "no second question");
        assert!(r.host.confirms.is_empty());
        r.until("the window to close", |r| r.host.closed);
        lives_on(r, &pids);
    }

    #[test]
    fn do_not_ask_again_with_close_is_stored_and_the_next_window_does_not_ask() {
        let mut r = rig(OnClose::Ask, Plan::default(), &[BUSY]);
        let sources = user_file(&r.w, &r.home.0.join("config"));
        let pids = r.pids();
        assert!(!close(&mut r));
        reply(&mut r, CloseChoice::Close, true);
        assert_eq!(saved(&sources), "on_close = \"close\"");
        assert!(r.host.closed);
        gone(&mut r, &pids);
        // A window that starts from the file.
        let loaded = crabitty_config::load(&sources).expect("the file loads");
        assert_eq!(loaded.config.sessions.on_close, OnClose::Close);
        let mut next = rig_with(loaded.config, Plan::default(), &[BUSY]);
        assert!(close(&mut next), "it closes now");
        assert!(next.host.asked.is_empty() && next.host.confirms.is_empty());
        assert_eq!(next.daemon.seen(|s| s.connects), 0);
    }

    #[test]
    fn the_detach_setting_hands_over_a_window_where_something_runs_without_a_question() {
        let mut r = rig(OnClose::Detach, Plan::default(), &[BUSY, TICK]);
        r.run("new_tab").expect("a tab");
        let pids = r.pids();
        assert!(!close(&mut r), "the window closes when the session is made");
        assert!(r.host.asked.is_empty() && r.host.confirms.is_empty());
        assert!(r.w.handover_active());
        r.until("the window to close", |r| r.host.closed);
        lives_on(r, &pids);
    }

    #[test]
    fn the_detach_setting_ends_a_window_where_nothing_runs_without_a_question() {
        // Idle shells are not handed over: the window ends as with `ask`,
        // and the stored answer asks nothing, also under
        // `tabs.confirm_close = "always"`.
        for confirm in [ConfirmClose::Running, ConfirmClose::Always] {
            let mut c = config(OnClose::Detach);
            c.tabs.confirm_close = confirm;
            let mut r = rig_with(c, Plan::default(), &[ECHO, TICK]);
            r.run("new_tab").expect("a tab");
            let pids = r.pids();
            assert!(close(&mut r), "it closes now: {confirm:?}");
            assert!(r.host.asked.is_empty() && r.host.confirms.is_empty());
            assert!(!r.w.handover_active());
            assert_eq!(r.daemon.seen(|s| s.connects), 0, "nothing is handed over");
            r.w.close_now(&mut r.host, CloseTarget::Window);
            gone(&mut r, &pids);
        }
    }

    /// The two stored answers, cell by cell: what a close request does
    /// in a plain and in a session window, with and without something
    /// running, under either `tabs.confirm_close` that can ask. In a
    /// plain window idle shells are not worth a session; a session window
    /// acts on its session whether something runs or not. Broken, a stored
    /// Close would leave an idle session running behind the window.
    #[test]
    fn the_stored_answers_act_on_a_session_whether_or_not_something_runs() {
        #[derive(Clone, Copy, Debug)]
        enum Kind {
            Plain { runs: bool },
            Session { running: Option<bool> },
        }
        let table = [
            (Kind::Plain { runs: false }, OnClose::Detach, Step::End),
            (Kind::Plain { runs: false }, OnClose::Close, Step::End),
            (Kind::Plain { runs: true }, OnClose::Detach, Step::HandOver),
            (Kind::Plain { runs: true }, OnClose::Close, Step::End),
            (
                Kind::Session {
                    running: Some(false),
                },
                OnClose::Detach,
                Step::Leave,
            ),
            (
                Kind::Session {
                    running: Some(false),
                },
                OnClose::Close,
                Step::EndSession,
            ),
            (
                Kind::Session {
                    running: Some(true),
                },
                OnClose::Detach,
                Step::Leave,
            ),
            (
                Kind::Session {
                    running: Some(true),
                },
                OnClose::Close,
                Step::EndSession,
            ),
            (
                Kind::Session { running: None },
                OnClose::Detach,
                Step::Leave,
            ),
            (
                Kind::Session { running: None },
                OnClose::Close,
                Step::EndSession,
            ),
        ];
        for confirm in [ConfirmClose::Running, ConfirmClose::Always] {
            for (kind, policy, want) in table {
                let mut c = config(policy);
                c.tabs.confirm_close = confirm;
                let step = match kind {
                    Kind::Plain { runs } => {
                        let script = if runs { BUSY } else { ECHO };
                        rig_with(c, Plan::default(), &[script]).w.close_state().step
                    }
                    Kind::Session { running } => {
                        // `None`: the daemon has no facts of the second
                        // pane, so whether something runs is not known.
                        let link = FakeLink::default();
                        session_window_running(&link, c, running, None)
                            .0
                            .close_state()
                            .step
                    }
                };
                assert_eq!(step, want, "{kind:?} {policy:?} {confirm:?}");
            }
        }
    }

    #[test]
    fn the_detach_setting_asks_after_a_hand_over_that_failed() {
        let mut r = rig(
            OnClose::Detach,
            Plan {
                end: End::Failed,
                ..Plan::default()
            },
            &[BUSY],
        );
        let pids = r.pids();
        r.run("close_window").expect("starts");
        assert!(r.host.asked.is_empty());
        r.settled();
        assert_eq!(r.w.banner(), Some("The session could not be started."));
        assert!(!r.host.closed);
        // The same again would fail the same way: now there is a choice.
        assert!(!close(&mut r));
        assert_eq!(r.host.asked.len(), 1);
        assert_eq!(r.daemon.seen(|s| s.connects), 1, "no second try by itself");
        reply(&mut r, CloseChoice::Close, false);
        assert!(r.host.closed);
        gone(&mut r, &pids);
    }

    #[test]
    fn the_close_setting_ends_the_programs_without_a_question() {
        let mut c = config(OnClose::Close);
        c.tabs.confirm_close = ConfirmClose::Always;
        let mut r = rig_with(c, Plan::default(), &[ECHO]);
        let pids = r.pids();
        assert!(close(&mut r), "it closes now");
        assert!(r.host.asked.is_empty() && r.host.confirms.is_empty());
        // The action does the same and ends the programs itself.
        let mut r = rig(OnClose::Close, Plan::default(), &[ECHO]);
        let more = r.pids();
        r.run("close_window").expect("closes");
        assert!(r.host.closed);
        assert!(r.host.asked.is_empty() && r.host.confirms.is_empty());
        assert_eq!(r.daemon.seen(|s| s.connects), 0);
        gone(&mut r, &more);
        drop(pids);
    }

    #[test]
    fn quitting_with_three_windows_asks_once_about_those_where_something_runs() {
        for choice in [CloseChoice::Detach, CloseChoice::Close] {
            let mut a = rig(OnClose::Ask, Plan::default(), &[BUSY]);
            let mut b = rig(OnClose::Ask, Plan::default(), &[TICK]);
            let (mut s, mut s_host, link) = session_window(OnClose::Ask);
            let (pids_a, pids_b) = (a.pids(), b.pids());
            // The action goes to the shell, which has every window.
            a.host.can_quit = true;
            a.run("quit").expect("quits");
            assert_eq!(a.host.quits, 1);
            assert!(a.host.asked.is_empty(), "the shell asks, once");
            let states = [a.w.close_state(), b.w.close_state(), s.close_state()];
            let QuitPlan::Ask(p) = quit_plan(&states) else {
                panic!("one question")
            };
            assert_eq!(p.title, "Close all 3 windows?");
            assert_eq!(p.name, None, "no name field when several windows close");
            for name in [folder(&a).as_str(), "work"] {
                assert!(p.detail.contains(&format!("\"{name}\"")), "{}", p.detail);
            }
            // The idle window is not offered: it closes either way.
            assert!(
                !p.detail
                    .contains(&format!("\"{}\"", b.w.proposed_session_name())),
                "{}",
                p.detail
            );
            assert!(
                p.detail
                    .ends_with(" Nothing runs in the other window: it closes."),
                "{}",
                p.detail
            );
            assert!(
                p.detail.contains(&format!("run {BIN} attach -t NAME,")),
                "{}",
                p.detail
            );
            // One answer for all of them.
            a.w.quit_close(&mut a.host, Some(choice));
            b.w.quit_close(&mut b.host, Some(choice));
            s.quit_close(&mut s_host, Some(choice));
            for h in [&a.host, &b.host, &s_host] {
                assert!(h.asked.is_empty() && h.confirms.is_empty());
            }
            // The idle window ends its programs whatever the answer.
            assert!(b.host.closed);
            gone(&mut b, &pids_b);
            assert_eq!(b.daemon.seen(|s| s.connects), 0);
            if choice == CloseChoice::Detach {
                assert!(s_host.closed && link.detached() && !told_to_end(&link));
                a.until("the first window to close", |r| r.host.closed);
                let name = folder(&a);
                a.daemon.seen(|s| assert_eq!(s.reserves[0].name, name));
                lives_on(a, &pids_a);
            } else {
                assert!(a.host.closed);
                assert!(told_to_end(&link) && !s_host.closed);
                ended(&mut s, &mut s_host, &link);
                assert!(s_host.closed);
                gone(&mut a, &pids_a);
                assert_eq!(a.daemon.seen(|s| s.connects), 0);
            }
        }
    }

    #[test]
    fn quitting_asks_about_an_idle_session_but_not_about_idle_shells() {
        // Broken, quitting would let go of an idle session without a word
        // (it keeps running), or would ask about idle plain windows.
        let mut a = rig(OnClose::Ask, Plan::default(), &[ECHO]);
        let mut b = rig(OnClose::Ask, Plan::default(), &[TICK]);
        let link = FakeLink::default();
        let (mut s, mut s_host) =
            session_window_running(&link, config(OnClose::Ask), Some(false), None);
        let (pids_a, pids_b) = (a.pids(), b.pids());
        let QuitPlan::Ask(p) = quit_plan(&[a.w.close_state(), b.w.close_state(), s.close_state()])
        else {
            panic!("one question, about the session")
        };
        assert!(p.detail.contains("\"work\""), "{}", p.detail);
        assert_eq!(p.close_all.as_deref(), Some("Close all"));
        assert!(
            p.detail
                .ends_with(" Nothing runs in the other 2 windows: they close."),
            "{}",
            p.detail
        );
        a.w.quit_close(&mut a.host, Some(CloseChoice::Detach));
        b.w.quit_close(&mut b.host, Some(CloseChoice::Detach));
        s.quit_close(&mut s_host, Some(CloseChoice::Detach));
        for h in [&a.host, &b.host, &s_host] {
            assert!(h.closed && h.asked.is_empty() && h.confirms.is_empty());
        }
        assert!(link.detached() && !told_to_end(&link), "the session stays");
        gone(&mut a, &pids_a);
        gone(&mut b, &pids_b);
        assert_eq!(a.daemon.seen(|s| s.connects), 0, "nothing was handed over");
    }

    #[test]
    fn close_all_in_a_quit_changes_no_window_by_itself() {
        // The shell opens the confirmation of Close all from one window
        // instead; broken, every window would act on an answer the person
        // has not confirmed.
        let mut a = rig(OnClose::Ask, Plan::default(), &[BUSY]);
        let (mut s, mut s_host, link) = session_window(OnClose::Ask);
        a.w.quit_close(&mut a.host, Some(CloseChoice::CloseAll));
        s.quit_close(&mut s_host, Some(CloseChoice::CloseAll));
        assert!(!a.host.closed && !a.w.handover_active());
        assert!(!s_host.closed && !link.detached() && !told_to_end(&link));
    }

    #[test]
    fn quitting_cancelled_leaves_every_window() {
        let mut a = rig(OnClose::Ask, Plan::default(), &[ECHO]);
        let (mut s, mut s_host, link) = session_window(OnClose::Ask);
        a.w.quit_close(&mut a.host, Some(CloseChoice::Cancel));
        s.quit_close(&mut s_host, Some(CloseChoice::Cancel));
        assert!(!a.host.closed && !a.w.handover_active());
        assert!(!s_host.closed && !link.detached() && !told_to_end(&link));
    }

    #[test]
    fn quitting_with_a_setting_that_does_not_ask_asks_nothing() {
        // `detach`: every window where something runs is kept.
        let mut a = rig(OnClose::Detach, Plan::default(), &[BUSY]);
        let (mut s, mut s_host, link) = session_window(OnClose::Detach);
        let pids = a.pids();
        assert_eq!(
            quit_plan(&[a.w.close_state(), s.close_state()]),
            QuitPlan::Close
        );
        a.w.quit_close(&mut a.host, None);
        s.quit_close(&mut s_host, None);
        assert!(s_host.closed && link.detached() && !told_to_end(&link));
        a.until("the window to close", |r| r.host.closed);
        assert!(a.host.asked.is_empty() && a.host.confirms.is_empty());
        lives_on(a, &pids);
        // `close`: every window ends its programs.
        let mut a = rig(OnClose::Close, Plan::default(), &[ECHO]);
        let (mut s, mut s_host, link) = session_window(OnClose::Close);
        let pids = a.pids();
        assert_eq!(
            quit_plan(&[a.w.close_state(), s.close_state()]),
            QuitPlan::Close
        );
        a.w.quit_close(&mut a.host, None);
        s.quit_close(&mut s_host, None);
        assert!(a.host.closed && told_to_end(&link));
        assert_eq!(a.daemon.seen(|s| s.connects), 0);
        gone(&mut a, &pids);
    }

    #[test]
    fn quitting_with_a_window_that_cannot_be_detached_says_so_and_closes_it() {
        let mut a = rig(OnClose::Ask, Plan::default(), &[BUSY]);
        let mut c = config(OnClose::Ask);
        c.tabs.confirm_close = ConfirmClose::Always;
        let mut stuck = local_window(c);
        let mut stuck_host = TestHost::asking();
        let pids = a.pids();
        let QuitPlan::Ask(p) = quit_plan(&[a.w.close_state(), stuck.close_state()]) else {
            panic!("one question")
        };
        assert!(
            p.detail
                .ends_with(" 1 window cannot be detached: its programs end either way."),
            "{}",
            p.detail
        );
        a.w.quit_close(&mut a.host, Some(CloseChoice::Detach));
        stuck.quit_close(&mut stuck_host, Some(CloseChoice::Detach));
        assert!(stuck_host.closed, "it closes, as the question said");
        assert!(stuck_host.confirms.is_empty(), "and asks nothing more");
        a.until("the window to close", |r| r.host.closed);
        lives_on(a, &pids);
        // Alone, such windows get one question with no Detach; Close
        // closes each.
        let mut c = config(OnClose::Ask);
        c.tabs.confirm_close = ConfirmClose::Always;
        let mut one = local_window(c.clone());
        let mut two = local_window(c);
        let QuitPlan::Ask(r) = quit_plan(&[one.close_state(), two.close_state()]) else {
            panic!("one question")
        };
        assert_eq!(r.title, "Close all 2 windows?");
        assert_eq!(
            r.no_detach.as_deref(),
            Some("None of these windows can be detached.")
        );
        let (mut h1, mut h2) = (TestHost::default(), TestHost::default());
        one.quit_close(&mut h1, Some(CloseChoice::Close));
        two.quit_close(&mut h2, Some(CloseChoice::Close));
        assert!(h1.closed && h2.closed);
        assert!(h1.confirms.is_empty() && h2.confirms.is_empty());
    }

    #[test]
    fn quit_in_a_shell_that_cannot_quit_closes_this_window() {
        let mut r = rig(OnClose::Ask, Plan::default(), &[BUSY]);
        r.run("quit").expect("acts on this window");
        assert_eq!(r.host.quits, 0);
        assert_eq!(r.host.asked.len(), 1);
        assert!(!r.host.closed);
        // Where nothing runs it just closes.
        let mut r = rig(OnClose::Ask, Plan::default(), &[ECHO]);
        r.run("quit").expect("acts on this window");
        assert!(r.host.closed && r.host.asked.is_empty());
    }

    #[test]
    fn closing_a_tab_or_a_pane_asks_detach_or_close_and_the_last_asks_for_the_window() {
        // Broken, a tab or a pane would only offer a yes or no, and the
        // window's last tab would end everything without the window's
        // question.
        let mut c = config(OnClose::Ask);
        c.tabs.confirm_close = ConfirmClose::Always;
        let mut r = rig_with(c, Plan::default(), &[ECHO, ECHO, ECHO]);
        r.run("new_tab").expect("a tab");
        r.run("split_right").expect("a split");
        assert_eq!((r.w.tabs().len(), r.w.pane_ids().len()), (2, 3));
        // A pane: Detach or Close, no tick box, no third button.
        r.run("close_pane").expect("asks");
        assert!(r.host.confirms.is_empty());
        assert_eq!(r.host.asked.len(), 1);
        let p = r.host.asked[0].1.clone();
        assert_eq!(p.title, "Close this pane?");
        assert_eq!((p.detach.as_str(), p.close.as_str()), ("Detach", "Close"));
        assert_eq!(p.close_all, None);
        assert_eq!(p.remember, "");
        assert_eq!(p.others, None);
        assert_eq!(p.no_detach, None);
        reply(&mut r, CloseChoice::Close, false);
        assert_eq!(r.w.pane_ids().len(), 2);
        // A tab.
        r.run("close_tab").expect("asks");
        assert_eq!(r.host.asked.len(), 2);
        assert_eq!(r.host.asked[1].1.title, "Close this tab?");
        reply(&mut r, CloseChoice::Close, false);
        assert_eq!(r.w.tabs().len(), 1);
        assert!(!r.host.closed);
        // The last tab: the window's own question, with its three answers.
        r.run("close_tab").expect("asks");
        assert_eq!(r.host.asked.len(), 3);
        let p = r.host.asked[2].1.clone();
        assert_eq!(p.title, "Close this window?");
        assert_eq!(p.close_all.as_deref(), Some("Close all"));
        assert!(!r.host.closed);
        reply(&mut r, CloseChoice::Close, false);
        assert!(r.host.closed);
        assert!(r.host.confirms.is_empty());
        assert_eq!(r.daemon.seen(|s| s.connects), 0);
        // With `tabs.confirm_close = "never"` a tab closes at once.
        let mut c = config(OnClose::Ask);
        c.tabs.confirm_close = ConfirmClose::Never;
        let mut r = rig_with(c, Plan::default(), &[ECHO, ECHO]);
        r.run("new_tab").expect("a tab");
        r.run("close_tab").expect("closes");
        assert_eq!(r.w.tabs().len(), 1);
        assert!(r.host.asked.is_empty() && r.host.confirms.is_empty());
    }

    #[test]
    fn a_window_whose_last_shell_exits_closes_without_a_question() {
        let mut r = rig(OnClose::Ask, Plan::default(), &["sleep 0.2"]);
        r.until("the window to close", |r| r.host.closed);
        assert!(r.host.asked.is_empty() && r.host.confirms.is_empty());
        assert_eq!(r.daemon.seen(|s| s.connects), 0);
    }

    #[test]
    fn a_window_without_a_way_to_the_daemon_has_no_detach() {
        if crate::instance::handover_connector().is_some() {
            return;
        }
        let mut c = config(OnClose::Ask);
        c.tabs.confirm_close = ConfirmClose::Always;
        let mut r = rig_with(c, Plan::default(), &[ECHO]);
        r.w.set_handover_connector(None);
        assert!(!close(&mut r));
        assert!(r.host.confirms.is_empty());
        assert_eq!(r.host.asked.len(), 1);
        assert_eq!(r.host.asked[0].1.title, "Close this window?");
        assert_eq!(
            r.host.asked[0].1.no_detach.as_deref(),
            Some("This window cannot be detached: sessions are not set up in this program.")
        );
        // With the default confirmation an idle window just closes.
        let mut r = rig(OnClose::Ask, Plan::default(), &[ECHO]);
        let pane = r.w.focused_pane();
        r.ready(pane, "ready");
        r.w.set_handover_connector(None);
        let state = r.w.close_state();
        assert!(matches!(state.step, Step::End | Step::Confirm));
        assert!(!state.detaches);
    }

    #[test]
    fn a_pane_that_is_not_a_local_program_means_no_detach() {
        let mut c = config(OnClose::Ask);
        c.tabs.confirm_close = ConfirmClose::Always;
        let mut w = local_window(c);
        w.set_handover_connector(Some(Arc::new(Door(Daemon::with(Plan::default())))));
        let mut host = TestHost::asking();
        assert!(!w.close_requested(&mut host));
        assert!(host.confirms.is_empty());
        assert_eq!(host.asked.len(), 1);
        let why = host.asked[0].1.no_detach.clone().expect("no Detach");
        assert!(why.contains("does not run a local program"), "{why}");
    }

    #[test]
    fn a_close_request_during_a_hand_over_waits_for_it() {
        let mut r = rig(OnClose::Ask, waiting(), &[ECHO]);
        let pane = r.w.focused_pane();
        r.ready(pane, "ready");
        let pids = r.pids();
        r.run("session_promote").expect("starts");
        assert!(r.w.banner().is_some_and(|b| b.starts_with("Making")));
        // The title bar's button, the action, and the button again.
        assert!(!close(&mut r));
        assert!(r.w.banner().is_some_and(|b| b.starts_with("Detaching")));
        r.run("close_window").expect("the window may always close");
        assert!(!close(&mut r));
        assert!(r.host.asked.is_empty() && r.host.confirms.is_empty());
        assert!(!r.host.closed && r.w.handover_active());
        std::thread::sleep(Duration::from_millis(50));
        r.wake();
        assert!(!r.host.closed, "it waits");
        r.daemon.plan(|p| p.wait = false);
        r.until("the window to close", |r| r.host.closed);
        r.daemon.seen(|s| {
            assert_eq!(s.connects, 1, "one hand-over");
            assert_eq!(s.reserves.len(), 1);
            assert!(s.abandoned.is_empty(), "and it was not stopped");
        });
        lives_on(r, &pids);
    }

    #[test]
    fn a_close_request_after_detach_was_chosen_starts_nothing_new() {
        let mut r = rig(OnClose::Ask, waiting(), &[BUSY]);
        let pids = r.pids();
        assert!(!close(&mut r));
        reply(&mut r, CloseChoice::Detach, false);
        assert!(r.w.handover_active());
        assert!(!close(&mut r));
        r.w.quit_close(&mut r.host, Some(CloseChoice::Detach));
        r.w.quit_close(&mut r.host, None);
        assert_eq!(r.host.asked.len(), 1);
        assert!(!r.host.closed);
        r.daemon.plan(|p| p.wait = false);
        r.until("the window to close", |r| r.host.closed);
        r.daemon.seen(|s| {
            assert_eq!(s.connects, 1, "one hand-over");
            assert_eq!(s.reserves.len(), 1);
            assert!(s.abandoned.is_empty(), "and it was not stopped");
        });
        lives_on(r, &pids);
    }

    #[test]
    fn a_hand_over_that_fails_after_a_close_request_keeps_the_window() {
        let mut r = rig(
            OnClose::Ask,
            Plan {
                wait: true,
                session_fails: true,
                ..Plan::default()
            },
            &[ECHO],
        );
        let pane = r.w.focused_pane();
        r.ready(pane, "ready");
        let pids = r.pids();
        r.run("session_promote").expect("starts");
        assert!(!close(&mut r));
        r.daemon.plan(|p| p.wait = false);
        r.settled();
        assert_eq!(r.w.banner(), Some("The layout was refused."));
        assert!(!r.host.closed && !r.w.is_session());
        assert_eq!(r.pids(), pids);
        assert!(runs(pids[0]));
    }

    #[test]
    fn a_transfer_that_is_being_stopped_is_not_turned_into_a_close() {
        let mut r = rig(OnClose::Ask, waiting(), &[BUSY]);
        r.run("session_promote").expect("starts");
        r.run("session_promote").expect("stops it");
        assert_eq!(r.w.banner(), Some("Stopping\u{2026}"));
        assert!(!close(&mut r));
        assert_eq!(r.w.banner(), Some("Stopping\u{2026}"));
        assert!(r.host.asked.is_empty());
        r.daemon.plan(|p| p.wait = false);
        r.settled();
        assert_eq!(r.w.banner(), Some("Stopped. The window is as it was."));
        assert!(!r.host.closed);
        // Now the window asks as usual.
        assert!(!close(&mut r));
        assert_eq!(r.host.asked.len(), 1);
    }

    #[test]
    fn a_parked_task_is_named_in_the_question() {
        let mut r = rig(OnClose::Ask, Plan::default(), &[TICK, ECHO]);
        r.run("park_pane").expect("parks the focused pane");
        assert_eq!(r.w.parked_panes().len(), 1);
        let pids = r.pids();
        assert_eq!(pids.len(), 2);
        assert!(!close(&mut r));
        let detail = r.host.asked[0].1.detail.clone();
        assert!(
            detail.contains("1 parked task is still running: \""),
            "{detail}"
        );
        assert!(r.host.confirms.is_empty(), "no second question");
        // Detach takes the parked task along.
        reply(&mut r, CloseChoice::Detach, false);
        r.until("the window to close", |r| r.host.closed);
        r.daemon
            .seen(|s| assert_eq!(s.reserves[0].parked, 1, "the parked task goes too"));
        lives_on(r, &pids);
    }

    // ------------------------------------------- nothing runs: no question

    #[test]
    fn an_idle_plain_window_closes_without_a_question_and_its_shells_end() {
        let mut r = rig(OnClose::Ask, Plan::default(), &[ECHO, TICK]);
        r.run("new_tab").expect("a tab");
        let pids = r.pids();
        assert_eq!(pids.len(), 2);
        assert!(close(&mut r), "it closes now");
        assert!(r.host.asked.is_empty() && r.host.confirms.is_empty());
        // The action ends the programs itself.
        let mut r = rig(OnClose::Ask, Plan::default(), &[ECHO, TICK]);
        r.run("new_tab").expect("a tab");
        let pids = r.pids();
        r.run("close_window").expect("closes");
        assert!(r.host.closed);
        assert!(r.host.asked.is_empty() && r.host.confirms.is_empty());
        assert_eq!(r.daemon.seen(|s| s.connects), 0, "no session was made");
        gone(&mut r, &pids);
    }

    #[test]
    fn confirm_close_always_still_asks_in_an_idle_plain_window() {
        let mut c = config(OnClose::Ask);
        c.tabs.confirm_close = ConfirmClose::Always;
        let mut r = rig_with(c, Plan::default(), &[ECHO]);
        assert!(!close(&mut r));
        assert_eq!(r.host.asked.len(), 1);
        assert!(r.host.confirms.is_empty());
        assert!(!r.host.closed);
    }

    // ------------------------------------------------ names from the folder

    #[test]
    fn the_name_in_the_field_names_the_session() {
        let mut r = rig(OnClose::Ask, Plan::default(), &[BUSY]);
        let pids = r.pids();
        assert!(!close(&mut r));
        detach_as(&mut r.w, &mut r.host, " mail ");
        r.until("the window to close", |r| r.host.closed);
        r.daemon
            .seen(|s| assert_eq!(s.reserves[0].name, "mail", "the edited name, trimmed"));
        lives_on(r, &pids);
    }

    #[test]
    fn a_name_that_breaks_the_rule_is_refused_and_the_window_stays() {
        let mut r = rig(OnClose::Ask, Plan::default(), &[BUSY]);
        let sources = user_file(&r.w, &r.home.0.join("config"));
        assert!(!close(&mut r));
        let id = r.host.asked[0].0;
        r.w.answer_close(
            &mut r.host,
            id,
            CloseAnswer {
                choice: CloseChoice::Detach,
                remember: true,
                name: Some("two words".into()),
            },
        );
        assert_eq!(
            r.w.banner(),
            Some(
                "A session name is 1 to 64 letters, digits, '.', '_' or '-'. The window was not \
                 closed."
            )
        );
        assert!(!r.host.closed && !r.w.handover_active());
        assert_eq!(r.daemon.seen(|s| s.connects), 0);
        assert_eq!(saved(&sources), "", "nothing stored either");
        // The question comes again.
        assert!(!close(&mut r));
        assert_eq!(r.host.asked.len(), 2);
    }

    #[test]
    fn a_name_another_window_has_moves_on_to_the_next_counter() {
        let mut other = rig(OnClose::Ask, Plan::default(), &[ECHO]);
        assert!(other.w.set_window_name("mail"));
        let mut r = rig(OnClose::Ask, Plan::default(), &[BUSY]);
        assert!(!close(&mut r));
        detach_as(&mut r.w, &mut r.host, "mail");
        r.until("the window to close", |r| r.host.closed);
        r.daemon.seen(|s| assert_eq!(s.reserves[0].name, "mail-2"));
        drop(other);
    }

    #[test]
    fn a_folder_names_the_session_and_a_taken_name_gets_a_counter() {
        let script = format!("mkdir -p 'my api' && cd 'my api' && {BUSY}");
        let mut a = rig(OnClose::Ask, Plan::default(), &[script.as_str()]);
        let pane = a.w.focused_pane();
        a.ready(pane, "ready");
        a.until("the folder", |r| r.w.proposed_session_name() == "my-api");
        // Another window of this process has that name: the next one.
        assert!(a.w.set_window_name("my-api"));
        let mut b = rig(
            OnClose::Ask,
            Plan {
                names_taken: 1,
                ..Plan::default()
            },
            &[script.as_str()],
        );
        let pane = b.w.focused_pane();
        b.ready(pane, "ready");
        b.until("the folder", |r| r.w.proposed_session_name() == "my-api-2");
        // The daemon has a session of that name too: one more.
        b.run("session_detach").expect("starts");
        b.until("the window to close", |r| r.host.closed);
        b.daemon.seen(|s| {
            let names: Vec<&str> = s.reserves.iter().map(|r| r.name.as_str()).collect();
            assert_eq!(names, ["my-api-2", "my-api-3"]);
        });
        drop(a);
    }

    #[test]
    fn a_window_the_person_named_keeps_its_name() {
        let mut r = rig(OnClose::Ask, Plan::default(), &[BUSY]);
        assert_ne!(r.w.proposed_session_name(), r.w.window_name());
        assert!(r.w.set_window_name("notes"));
        assert_eq!(r.w.proposed_session_name(), "notes");
        assert!(!close(&mut r));
        assert_eq!(r.host.asked[0].1.name.as_deref(), Some("notes"));
        r.run("session_promote").expect("starts");
        r.until("the session", |r| r.w.is_session());
        r.daemon.seen(|s| assert_eq!(s.reserves[0].name, "notes"));
    }

    #[test]
    fn the_stored_detach_names_a_window_where_something_runs_after_its_folder() {
        let mut r = rig(OnClose::Detach, Plan::default(), &[BUSY]);
        let pids = r.pids();
        let name = folder(&r);
        assert!(!close(&mut r));
        r.until("the window to close", |r| r.host.closed);
        r.daemon.seen(|s| assert_eq!(s.reserves[0].name, name));
        lives_on(r, &pids);
    }

    // ------------------------------------- one pane or tab of a plain window

    #[test]
    fn detach_pane_hands_that_pane_alone_to_the_daemon() {
        // Broken, the whole window would be handed over or closed, or the
        // pane's program would be signalled as it left the window.
        let mut r = rig(OnClose::Ask, Plan::default(), &[ECHO, TICK]);
        let first = r.w.focused_pane();
        r.ready(first, "ready");
        r.run("split_right").expect("a split");
        let moving = r.w.focused_pane();
        assert_ne!(moving, first);
        let pid = r.w.pane_by_id(moving).unwrap().process_id().expect("a pid");
        let name = folder(&r);
        r.run("detach_pane").expect("starts");
        assert!(r.host.asked.is_empty(), "the action asks nothing");
        r.until("the pane to leave", |r| !r.w.pane_ids().contains(&moving));
        assert_eq!(r.w.pane_ids(), vec![first]);
        assert!(!r.host.closed && !r.w.is_session() && !r.w.handover_active());
        r.daemon.seen(|s| {
            assert_eq!(s.reserves.len(), 1);
            let res = &s.reserves[0];
            assert_eq!((res.tabs, res.panes, res.parked), (1, 1, 0));
            assert_eq!(res.name, name, "named after its folder");
        });
        assert_eq!(
            r.w.toast(),
            Some(format!("Detached as '{name}'. Find it in the overview.").as_str())
        );
        std::thread::sleep(Duration::from_millis(200));
        assert!(runs(pid), "its program runs on");
        assert!(!r.hung_up(), "nothing was hung up");
        // The pane that stays still takes keys.
        r.type_text("still here");
        r.until("the typed keys", |r| r.text(first).contains("still here"));
    }

    #[test]
    fn a_busy_tab_asks_and_its_detach_hands_that_tab_alone_to_the_daemon() {
        // Broken, a tab where a program runs would close with only a yes or
        // no, or its Detach would take the whole window.
        let mut r = rig(OnClose::Ask, Plan::default(), &[ECHO, BUSY]);
        let first = r.w.focused_pane();
        r.ready(first, "ready");
        r.run("new_tab").expect("a tab");
        let busy = r.w.focused_pane();
        // Its script runs `stty` in the foreground before it says "ready"
        // and starts the program that stays: wait for the word first, or
        // the wait below may see `stty` and the close the gap after it.
        r.ready(busy, "ready");
        r.until("the program in the foreground", move |r| {
            r.w.pane_by_id(busy)
                .is_some_and(|p| p.program_running() == Some(true))
        });
        let pid = r.w.pane_by_id(busy).unwrap().process_id().expect("a pid");
        r.run("close_tab").expect("asks");
        assert_eq!(r.host.asked.len(), 1);
        let p = r.host.asked[0].1.clone();
        assert_eq!(p.title, "Close this tab?");
        assert_eq!(p.no_detach, None);
        reply(&mut r, CloseChoice::Detach, false);
        r.until("the tab to leave", |r| r.w.tabs().len() == 1);
        assert!(!r.host.closed && !r.w.is_session());
        r.daemon
            .seen(|s| assert_eq!((s.reserves[0].tabs, s.reserves[0].panes), (1, 1)));
        assert!(
            r.w.toast()
                .is_some_and(|t| t.starts_with("Detached as '") && t.ends_with("overview.")),
            "{:?}",
            r.w.toast()
        );
        std::thread::sleep(Duration::from_millis(200));
        assert!(runs(pid), "its program runs on");
    }

    #[test]
    fn a_pane_that_cannot_be_handed_over_has_no_detach_in_its_question() {
        // Broken, the question would offer a Detach that cannot work.
        let mut r = rig(OnClose::Ask, Plan::default(), &[ECHO, BUSY]);
        let first = r.w.focused_pane();
        r.ready(first, "ready");
        r.run("split_right").expect("a split");
        let busy = r.w.focused_pane();
        // Its script runs `stty` in the foreground before it says "ready"
        // and starts the program that stays: wait for the word first, or
        // the wait below may see `stty` and the close the gap after it.
        r.ready(busy, "ready");
        r.until("the program in the foreground", move |r| {
            r.w.pane_by_id(busy)
                .is_some_and(|p| p.program_running() == Some(true))
        });
        r.w.set_handover_connector(None);
        if crate::instance::handover_connector().is_some() {
            return;
        }
        r.run("close_pane").expect("asks");
        let p = r.host.asked.last().expect("a question").1.clone();
        assert_eq!(
            p.no_detach.as_deref(),
            Some("This pane cannot be detached: sessions are not set up in this program.")
        );
        // The action says the same as a banner.
        reply(&mut r, CloseChoice::Cancel, false);
        r.run("detach_pane").expect("refused with a banner");
        assert_eq!(
            r.w.banner(),
            Some("This pane cannot be detached: sessions are not set up in this program.")
        );
    }
}
