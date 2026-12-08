//! What a session window says about this account's own session daemon:
//! the older build's notice once per daemon start with its update button,
//! the newer build's notice, nothing for the same build or another host,
//! the daemon's sentence on the config file, and this program's file
//! replaced by an install. The daemon's stamps come from a scripted link
//! ([`DaemonLink`]), so older, newer, same and other builds are each
//! written down here.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_brand::{BuildOrder, compare_builds};
use crabitty_config::Config;
use crabitty_pty::ExitStatus;
use crabitty_render::{Renderer, SurfaceSize};
use crabitty_session_proto::intent::Intent;
use crabitty_text::{FontConfig, FontSystem, Hinting, Scale};

use super::super::TerminalWindow;
use super::super::session_tests::{FakeLink, NoWake};
use super::daemon_notice::{
    DAEMON_OLDER, NOT_NOW, UPDATE_NOW, UPDATED, UPDATING, daemon_older_no_bar, program_replaced,
    restart_advice, update_refusal_text, window_older,
};
use crate::session::{
    ChannelId, ClientAnswer, IntentId, LocalDaemon, Presence, SessionInfoView, SessionLink,
    SessionUpdate, UPDATE_NO_PROGRAM, ViewMode,
};
use crate::{ClipboardKind, ClipboardToken, Host, PointerShape, PromptId};

/// This window's stamp in these tests: a build with a time, so that a
/// newer daemon can be told (a build from a tree without its history has
/// none).
const OURS: &str = "1.2.3+aaaaaaaaaaaa.2000000000";
/// A daemon from before the stamp existed: its package version alone.
const BEFORE_STAMPS: &str = "1.2.2";
/// A daemon built earlier.
const OLDER: &str = "1.2.3+bbbbbbbbbbbb.1900000000";
/// A daemon built later.
const NEWER: &str = "1.2.4+cccccccccccc.2100000000";
/// Another build of the same time.
const OTHER: &str = "1.2.3+dddddddddddd.2000000000";

/// A daemon life no other test uses: the notice is once per daemon start
/// in the whole process, and the tests run in one.
fn epoch() -> u64 {
    static N: AtomicU64 = AtomicU64::new(0x5eed_0000_0000);
    N.fetch_add(1, Ordering::Relaxed)
}

/// [`FakeLink`] that also says the daemon it reached.
#[derive(Clone, Default)]
struct DaemonLink {
    inner: FakeLink,
    daemon: Arc<Mutex<Option<LocalDaemon>>>,
}

impl DaemonLink {
    fn say(&self, epoch: u64, version: &str, problem: Option<&str>) {
        *self.daemon.lock().unwrap() = Some(LocalDaemon {
            epoch,
            version: version.into(),
            config_problem: problem.map(str::to_owned),
        });
    }
}

impl SessionLink for DaemonLink {
    fn info(&self) -> SessionInfoView {
        self.inner.info()
    }
    fn send_intent(&self, i: Intent) -> IntentId {
        self.inner.send_intent(i)
    }
    fn take_updates(&self) -> Vec<SessionUpdate> {
        self.inner.take_updates()
    }
    fn report_area(&self, cols: u16, rows: u16, cell_px: (u16, u16)) {
        self.inner.report_area(cols, rows, cell_px);
    }
    fn presence(&self, p: Presence) {
        self.inner.presence(p);
    }
    fn answer(&self, a: ClientAnswer) {
        self.inner.answer(a);
    }
    fn set_view(&self, v: ViewMode) {
        self.inner.set_view(v);
    }
    fn open_channel(&self, plugin: &str, name: &str) -> Result<ChannelId, String> {
        self.inner.open_channel(plugin, name)
    }
    fn channel_send(&self, id: ChannelId, data: Vec<u8>) {
        self.inner.channel_send(id, data);
    }
    fn detach(&self) {
        self.inner.detach();
    }
    fn guest_of(&self) -> Option<String> {
        self.inner.guest_of()
    }
    fn local_daemon(&self) -> Option<LocalDaemon> {
        self.daemon.lock().unwrap().clone()
    }
}

/// A shell that records the bars it was asked to show; `bars` says
/// whether it has them.
#[derive(Default)]
struct Shell {
    bars: bool,
    offers: Vec<(PromptId, Vec<String>, Vec<String>)>,
    /// The bars it was asked to take away.
    hidden: Vec<PromptId>,
}

impl Host for Shell {
    fn request_redraw(&mut self) {}
    fn schedule_wake(&mut self, _: Instant) {}
    fn set_title(&mut self, _: &str) {}
    fn bell(&mut self) {}
    fn set_clipboard(&mut self, _: ClipboardKind, _: String) {}
    fn read_clipboard(&mut self, _: ClipboardKind, _: ClipboardToken) {}
    fn ask_clipboard_read(&mut self, _: PromptId) {}
    fn set_pointer(&mut self, _: PointerShape) {}
    fn set_ime_cursor_area(&mut self, _: [u32; 4]) {}
    fn request_surface_size(&mut self, _: u32, _: u32) {}
    fn set_decorations(&mut self, _: bool) {}
    fn close(&mut self, _: Option<ExitStatus>) {}
    fn show_offer(&mut self, id: PromptId, lines: &[String], buttons: &[String]) -> bool {
        if self.bars {
            self.offers.push((id, lines.to_vec(), buttons.to_vec()));
        }
        self.bars
    }
    fn hide_offer(&mut self, id: PromptId) {
        self.hidden.push(id);
    }
}

/// A session window on `link` whose own stamp is [`OURS`].
fn window(link: &DaemonLink) -> (TerminalWindow, Shell) {
    let mut config = Config::default();
    config.window.padding = 0;
    let fc = FontConfig {
        families: vec!["TestMono".into()],
        size_pt: 12.0,
        hinting: Hinting::None,
        ..FontConfig::default()
    };
    let fonts = FontSystem::new(
        &fc,
        Scale(1.0),
        Some(&crabitty_text::test_fonts::mono_record()),
    )
    .expect("test font loads");
    let surface = SurfaceSize {
        width: 800,
        height: 600,
        scale: Scale(1.0),
    };
    let pane = TerminalWindow::session_placeholder(&config, "Connecting", Arc::new(NoWake));
    let renderer = Renderer::new(fonts, crate::apply::render_options(&config), surface);
    let mut w = TerminalWindow::new(config, pane, renderer);
    w.disable_discovery();
    w.sessions_ui.daemon.ours = Some(OURS.into());
    let mut host = Shell {
        bars: true,
        ..Shell::default()
    };
    w.attach_session(&mut host, Box::new(link.clone()));
    (w, host)
}

fn wake(w: &mut TerminalWindow, host: &mut Shell) {
    w.on_wake(host, Instant::now());
}

/// The stamps of this file stand to [`OURS`] as their names say.
#[test]
fn the_stamps_of_these_tests_are_what_they_say() {
    assert_eq!(compare_builds(OURS, OURS), BuildOrder::Same);
    assert_eq!(compare_builds(OURS, BEFORE_STAMPS), BuildOrder::TheirsOlder);
    assert_eq!(compare_builds(OURS, OLDER), BuildOrder::TheirsOlder);
    assert_eq!(compare_builds(OURS, NEWER), BuildOrder::TheirsNewer);
    assert_eq!(compare_builds(OURS, OTHER), BuildOrder::Different);
}

/// Broken, this shows the older daemon's notice missing, shown again on
/// every wake or in every window of the process, its line or buttons
/// changed, or not shown again after the daemon started anew (another
/// life).
#[test]
fn an_older_daemon_is_offered_its_update_once_per_daemon_start() {
    for old in [BEFORE_STAMPS, OLDER] {
        let link = DaemonLink::default();
        let (mut w, mut host) = window(&link);
        let life = epoch();
        link.say(life, old, None);
        wake(&mut w, &mut host);
        assert_eq!(host.offers.len(), 1, "{old}");
        let (_, lines, buttons) = &host.offers[0];
        assert_eq!(lines, &[DAEMON_OLDER.to_owned()]);
        assert_eq!(
            DAEMON_OLDER,
            "The session daemon is from an older build. Update it now? Your sessions keep \
             running."
        );
        assert_eq!(buttons, &[UPDATE_NOW.to_owned(), NOT_NOW.to_owned()]);
        assert_eq!(
            w.session_daemon_state(),
            Some((BuildOrder::TheirsOlder, None))
        );
        // The same daemon start again, and a word on the config file: no
        // second notice.
        wake(&mut w, &mut host);
        link.say(life, old, Some("A sentence."));
        wake(&mut w, &mut host);
        assert_eq!(host.offers.len(), 1);
        // Another window of the process: the same start was noticed.
        let link2 = DaemonLink::default();
        let (mut w2, mut host2) = window(&link2);
        link2.say(life, old, None);
        wake(&mut w2, &mut host2);
        assert!(host2.offers.is_empty());
        assert_eq!(
            w2.session_daemon_state(),
            Some((BuildOrder::TheirsOlder, None)),
            "the settings still hear of it"
        );
        // The daemon started again (another life): a notice again.
        link2.say(epoch(), old, None);
        wake(&mut w2, &mut host2);
        assert_eq!(host2.offers.len(), 1);
    }
}

/// Broken, this shows the bar "The session daemon is from an older
/// build. Update it now?" left over a window whose daemon was updated
/// meanwhile from somewhere else (the command, an install), offering an
/// update that is done; or a bar taken away while the daemon is still an
/// older one, or taken away twice.
#[test]
fn the_bar_goes_when_the_daemon_was_updated_elsewhere() {
    for now in [OURS, NEWER] {
        let link = DaemonLink::default();
        let (mut w, mut host) = window(&link);
        link.say(epoch(), OLDER, None);
        wake(&mut w, &mut host);
        assert_eq!(host.offers.len(), 1);
        let id = host.offers[0].0;
        // A word on the config file from the same older daemon, and the
        // same daemon started again: the bar stays (the second start asks
        // again, which replaces the bar).
        link.say(epoch(), OLDER, Some("A sentence."));
        wake(&mut w, &mut host);
        assert!(host.hidden.is_empty(), "still an older daemon");
        let id = host.offers.last().map_or(id, |o| o.0);
        // The daemon was handed over to this build, or to a newer one.
        link.say(epoch(), now, None);
        wake(&mut w, &mut host);
        assert_eq!(host.hidden, vec![id], "{now}");
        // The bar is gone for the window: its button's answer, should it
        // still come, starts no update.
        w.offer_answered(&mut host, id, Some(0));
        assert_ne!(w.banner(), Some(UPDATING));
        wake(&mut w, &mut host);
        assert_eq!(host.hidden, vec![id], "taken away once");
    }
}

/// Broken, this shows a build that is neither older nor newer (the same
/// time, another id) passed over in silence, though it is not the
/// installed one.
#[test]
fn another_build_is_offered_the_update_too() {
    let link = DaemonLink::default();
    let (mut w, mut host) = window(&link);
    link.say(epoch(), OTHER, None);
    wake(&mut w, &mut host);
    assert_eq!(host.offers.len(), 1);
    assert_eq!(
        w.session_daemon_state(),
        Some((BuildOrder::Different, None))
    );
}

/// Broken, this shows a window offering to update a daemon newer than
/// itself (which would put the older build back), or saying nothing.
#[test]
fn a_newer_daemon_says_this_window_is_older_without_a_button() {
    let link = DaemonLink::default();
    let (mut w, mut host) = window(&link);
    link.say(epoch(), NEWER, None);
    wake(&mut w, &mut host);
    assert!(host.offers.is_empty(), "no button");
    assert_eq!(w.banner(), Some(window_older().as_str()));
    assert_eq!(
        window_older(),
        format!(
            "This window is from an older build than the session daemon. Restart {} to use \
             the update.",
            crabitty_brand::PRODUCT_NAME
        )
    );
    assert_eq!(
        w.session_daemon_state(),
        Some((BuildOrder::TheirsNewer, None))
    );
}

/// Broken, this shows a notice for the very build the window runs.
#[test]
fn the_same_build_says_nothing() {
    let link = DaemonLink::default();
    let (mut w, mut host) = window(&link);
    link.say(epoch(), OURS, None);
    wake(&mut w, &mut host);
    assert!(host.offers.is_empty());
    assert_eq!(w.banner(), None);
    assert_eq!(w.session_daemon_state(), Some((BuildOrder::Same, None)));
}

/// Broken, this shows the notice (and its button, which updates the local
/// daemon) for a daemon on another host, another account's session or a
/// link that says no local daemon, or the settings told of one.
#[test]
fn no_notice_for_a_daemon_that_is_not_this_accounts_own_here() {
    // Over SSH: the link's alias.
    let link = DaemonLink::default();
    let mut over_ssh = super::super::session_tests::info(
        crate::session::Role::ReadWrite,
        ViewMode::Follow,
        crate::session::ConnectionState::Connected { screen_mode: false },
    );
    over_ssh.alias = Some("build".into());
    over_ssh.host = "build".into();
    link.inner.with(|s| s.info = Some(over_ssh));
    let (mut w, mut host) = window(&link);
    link.say(epoch(), OLDER, Some("A sentence of that host."));
    wake(&mut w, &mut host);
    assert!(host.offers.is_empty());
    assert_eq!(w.banner(), None);
    assert_eq!(w.session_daemon_state(), None);
    // Another account's session.
    let link = DaemonLink::default();
    link.inner.with(|s| s.guest_of = Some("dana".into()));
    let (mut w, mut host) = window(&link);
    link.say(epoch(), OLDER, None);
    wake(&mut w, &mut host);
    assert!(host.offers.is_empty());
    assert_eq!(w.session_daemon_state(), None);
    // A link that says no local daemon.
    let link = DaemonLink::default();
    let (mut w, mut host) = window(&link);
    wake(&mut w, &mut host);
    assert!(host.offers.is_empty());
    assert_eq!(w.session_daemon_state(), None);
}

/// Broken, this shows a shell without the bar leaving the person without
/// a word, or with a command that is not the one that updates the daemon.
#[test]
fn without_the_bar_the_notice_names_the_command() {
    let link = DaemonLink::default();
    let (mut w, mut host) = window(&link);
    host.bars = false;
    link.say(epoch(), OLDER, None);
    wake(&mut w, &mut host);
    assert_eq!(w.banner(), Some(daemon_older_no_bar().as_str()));
    assert!(
        daemon_older_no_bar().contains(&format!(
            "`{} sessiond --upgrade`",
            crabitty_brand::BINARY_NAME
        )),
        "{}",
        daemon_older_no_bar()
    );
}

/// Waits (by waking the window) until the update's answer is shown.
fn answered(w: &mut TerminalWindow, host: &mut Shell, want: &str) {
    let end = Instant::now() + Duration::from_secs(10);
    while w.banner() != Some(want) {
        assert!(
            Instant::now() < end,
            "the window said {:?}, not {want:?}",
            w.banner()
        );
        std::thread::sleep(Duration::from_millis(10));
        wake(w, host);
    }
}

/// Broken, this shows the button not running the update, "Not now" or
/// another bar's answer running it, the update run twice, its success
/// not said, or its refusal changed, without the way out where restarting
/// is the only one.
#[test]
fn the_button_runs_the_update_and_says_how_it_went() {
    let runs = Arc::new(AtomicUsize::new(0));
    let answer: Arc<Mutex<Result<String, String>>> = Arc::new(Mutex::new(Ok("done".into())));
    let make = |link: &DaemonLink| {
        let (mut w, host) = window(link);
        let (r, a) = (runs.clone(), answer.clone());
        w.sessions_ui.daemon.updater = Some(Arc::new(move || {
            r.fetch_add(1, Ordering::SeqCst);
            a.lock().unwrap().clone()
        }));
        (w, host)
    };
    // "Not now": nothing runs.
    let link = DaemonLink::default();
    let (mut w, mut host) = make(&link);
    link.say(epoch(), OLDER, None);
    wake(&mut w, &mut host);
    let id = host.offers[0].0;
    w.offer_answered(&mut host, PromptId(id.0 + 1000), Some(0));
    w.offer_answered(&mut host, id, Some(1));
    w.offer_answered(&mut host, id, Some(0));
    std::thread::sleep(Duration::from_millis(50));
    wake(&mut w, &mut host);
    assert_eq!(runs.load(Ordering::SeqCst), 0, "nothing ran");

    // The button: the update runs once, and its success is said.
    let link = DaemonLink::default();
    let (mut w, mut host) = make(&link);
    link.say(epoch(), OLDER, None);
    wake(&mut w, &mut host);
    let id = host.offers[0].0;
    w.offer_answered(&mut host, id, Some(0));
    assert_eq!(w.banner(), Some(UPDATING));
    answered(&mut w, &mut host, UPDATED);
    assert_eq!(UPDATED, "Session daemon updated.");
    w.offer_answered(&mut host, id, Some(0));
    std::thread::sleep(Duration::from_millis(50));
    wake(&mut w, &mut host);
    assert_eq!(runs.load(Ordering::SeqCst), 1, "once");

    // A refusal as it came, and the way out where restarting is the only
    // one.
    *answer.lock().unwrap() = Err("no running daemon accepts upgrades (x: gone)".into());
    let link = DaemonLink::default();
    let (mut w, mut host) = make(&link);
    link.say(epoch(), OLDER, None);
    wake(&mut w, &mut host);
    let id = host.offers[0].0;
    w.offer_answered(&mut host, id, Some(0));
    let want = format!(
        "The session daemon was not updated: no running daemon accepts upgrades (x: gone). {}",
        restart_advice()
    );
    answered(&mut w, &mut host, &want);
}

/// Broken, this shows the session program's refusal changed or added to
/// where it already says what to do, a fragment not made a sentence, a
/// control or direction character reaching the window, or the way out
/// missing where restarting is the only one.
#[test]
fn refusals_are_shown_as_they_are() {
    let full = "/opt/x/session-program can be changed by other accounts, so the session daemon \
                does not start it. Make it changeable by you alone (chmod go-w), then try again.";
    assert_eq!(update_refusal_text(full), full);
    let capital = "The session daemon was not updated, because it was busy. Try again.";
    assert_eq!(update_refusal_text(capital), capital);
    assert_eq!(
        update_refusal_text("the daemon is stopping"),
        "The session daemon was not updated: the daemon is stopping."
    );
    assert_eq!(
        update_refusal_text(""),
        "The session daemon was not updated."
    );
    let hostile = update_refusal_text("a\u{1b}[2Jb\u{202e}c\nd");
    assert!(
        !hostile.chars().any(|c| c.is_control() || c == '\u{202e}'),
        "{hostile:?}"
    );
    assert!(update_refusal_text(&"x".repeat(5000)).chars().count() < 1200);
    assert_eq!(
        update_refusal_text(UPDATE_NO_PROGRAM),
        format!("{UPDATE_NO_PROGRAM} {}", restart_advice())
    );
    assert_eq!(
        restart_advice(),
        format!(
            "To restart the daemon, run `{} kill-server` in a terminal, then open a new window. \
             This ends every session of the daemon.",
            crabitty_brand::BINARY_NAME
        )
    );
}

/// Broken, this shows the daemon's sentence on the config file missing,
/// shown again on every wake, not shown again when it changed, not handed
/// to the settings, or a control character of it reaching the window.
#[test]
fn the_config_files_sentence_is_shown_once_and_again_when_it_changes() {
    let link = DaemonLink::default();
    let (mut w, mut host) = window(&link);
    let life = epoch();
    let first = "The session daemon could not read your config file; it keeps the settings it had.";
    link.say(life, OURS, Some(first));
    wake(&mut w, &mut host);
    assert_eq!(w.banner(), Some(first));
    assert_eq!(
        w.session_daemon_state(),
        Some((BuildOrder::Same, Some(first.to_owned())))
    );
    w.banner = None;
    wake(&mut w, &mut host);
    assert_eq!(w.banner(), None, "once");
    let second = "The session daemon runs as root and does not allow a setting in your config \
                  file; it keeps the settings it had.";
    link.say(life, OURS, Some(second));
    wake(&mut w, &mut host);
    assert_eq!(w.banner(), Some(second), "again when it changed");
    // It could read it again, then not: said again.
    w.banner = None;
    link.say(life, OURS, None);
    wake(&mut w, &mut host);
    assert_eq!(w.session_daemon_state(), Some((BuildOrder::Same, None)));
    link.say(life, OURS, Some(second));
    wake(&mut w, &mut host);
    assert_eq!(w.banner(), Some(second));
    // Text only.
    link.say(life, OURS, Some("bad\u{1b}[31m\u{202e} file\u{7}"));
    wake(&mut w, &mut host);
    let shown = w.banner().unwrap().to_owned();
    assert!(
        !shown.chars().any(|c| c.is_control() || c == '\u{202e}'),
        "{shown:?}"
    );
    let (_, problem) = w.session_daemon_state().unwrap();
    assert!(
        !problem
            .unwrap()
            .chars()
            .any(|c| c.is_control() || c == '\u{202e}')
    );
}

/// Broken, this shows a window that runs a replaced program file saying
/// nothing, saying it more than once, or a window of an unchanged program
/// saying it.
#[test]
fn a_replaced_program_file_is_said_once_per_window() {
    let link = DaemonLink::default();
    let (mut w, _host) = window(&link);
    w.sessions_ui.daemon.program_replaced = Some(true);
    w.check_program_replaced();
    assert_eq!(w.banner(), Some(program_replaced().as_str()));
    assert_eq!(
        program_replaced(),
        format!(
            "Restart {} to use the update.",
            crabitty_brand::PRODUCT_NAME
        )
    );
    w.banner = None;
    w.check_program_replaced();
    assert_eq!(w.banner(), None, "once per window");
    // The next window says it too.
    let (mut w2, _host2) = window(&link);
    w2.sessions_ui.daemon.program_replaced = Some(true);
    w2.check_program_replaced();
    assert_eq!(w2.banner(), Some(program_replaced().as_str()));
    // An unchanged program: nothing.
    let (mut w3, _host3) = window(&link);
    w3.sessions_ui.daemon.program_replaced = Some(false);
    w3.check_program_replaced();
    assert_eq!(w3.banner(), None);
    // And the real look at this test program: not replaced.
    let (mut w4, _host4) = window(&link);
    w4.check_program_replaced();
    assert_eq!(w4.banner(), None);
}

/// Broken, this shows an ordinary window claiming a daemon state for the
/// settings.
#[test]
fn an_ordinary_window_has_no_daemon_state() {
    let w = super::super::session_tests::local_window(Config::default());
    assert_eq!(w.session_daemon_state(), None);
}

/// Broken, this shows the settings window of a session whose daemon is
/// from an older build saying nothing on the rows the daemon reads (the
/// person changes the shell and nothing happens, with no word why), the
/// daemon's sentence on the config file missing there, or an ordinary
/// window's settings blaming a daemon it does not have.
#[test]
fn the_settings_rows_hear_of_the_daemon_through_the_window() {
    use crate::settings::SettingsModel;
    use crate::settings::effect::{DAEMON_OLDER as ROW_NOTE, DaemonFacts, Facts};
    let system = crabitty_config::System::current();
    let config = Config::default();
    let model = |f: &Facts| {
        SettingsModel::build_for(&config, &Default::default(), system).with_facts(&config, f)
    };
    let link = DaemonLink::default();
    let (mut w, mut host) = window(&link);
    link.say(epoch(), OLDER, Some("The daemon's sentence."));
    wake(&mut w, &mut host);
    let mut facts = Facts::unknown(system);
    w.fill_settings_facts(&mut facts);
    assert!(facts.window.is_some_and(|f| f.session));
    assert_eq!(
        facts.daemon,
        Some(DaemonFacts {
            order: BuildOrder::TheirsOlder,
            config_problem: Some("The daemon's sentence.".to_owned()),
        })
    );
    let m = model(&facts);
    let note = m.row("shell.program").and_then(|r| r.note.clone());
    let note = note.expect("a row the daemon reads has a note");
    assert!(note.contains(ROW_NOTE), "{note}");
    assert!(note.contains("The daemon's sentence."), "{note}");
    // A row only the window reads says nothing of the daemon.
    let font = m.row("font.size").and_then(|r| r.note.clone());
    assert!(
        font.as_ref().is_none_or(|n| !n.contains(ROW_NOTE)),
        "{font:?}"
    );

    // An ordinary window: no daemon, no such note.
    let plain = super::super::session_tests::local_window(Config::default());
    let mut facts = Facts::unknown(system);
    plain.fill_settings_facts(&mut facts);
    assert_eq!(facts.daemon, None);
    let m = model(&facts);
    assert_eq!(m.row("shell.program").and_then(|r| r.note.clone()), None);
}
