//! The window's status bar (`[status_bar]`): its band among the others,
//! that `show = "off"` leaves every rectangle as it was, its hits and
//! clicks, where its figures come from and when they stop, and when it
//! asks to be drawn again.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_config::Config;
use crabitty_config::model::TabBarMode;
use crabitty_config::status_bar::{BarCommand, BarItem, BarShow, CommandPlace};
use crabitty_hoststat::command::{End, Output, Spec};
use crabitty_hoststat::{Disk, Sample, Space};
use crabitty_render::{Renderer, SurfaceSize};
use crabitty_session_proto::intent::{Intent, SizePolicy};
use crabitty_text::{FontConfig, FontSystem, Hinting, Scale};
use crabitty_vt_core::input::{Modifiers, MouseButton};

use super::session_tests::{
    FakeLink, NoWake, TestHost, info, layout_update, local_window, split_layout,
};
use super::status_bar::{Hub, Runner, Source};
use super::{Bands, TerminalWindow};
use crate::chrome::{CaptionMode, ChromeHit};
use crate::input::{MouseInput, MouseInputKind};
use crate::layout::TabId;
use crate::session::{
    CallRefused, ChannelId, ClientAnswer, ConnectionState, HostFigures, IntentId, Presence, Role,
    SessionInfoView, SessionLink, SessionUpdate, StatsSpec, ViewMode,
};
use crate::status_bar::{BarFigures, BarHit, NO_FIGURE, OLDER_DAEMON_TOOLTIP};
use crate::{Host, Pane};

// ---------------------------------------------------------------- helpers

fn items(list: &[&str]) -> Vec<BarItem> {
    list.iter()
        .map(|i| BarItem::parse(i).expect("an item"))
        .collect()
}

/// A configuration with the bar at `show`, holding `left` and `right`
/// (the centre keeps its default, the tabs).
fn bar_config(show: BarShow, left: &[&str], right: &[&str]) -> Config {
    let mut c = Config::default();
    c.window.padding = 0;
    c.status_bar.show = show;
    c.status_bar.left = items(left);
    c.status_bar.right = items(right);
    c
}

fn here(name: &str) -> BarCommand {
    BarCommand {
        name: name.into(),
        argv: vec!["true".into()],
        command: None,
        shell: false,
        interval: crabitty_config::units::Duration::from_secs(10),
        timeout: crabitty_config::units::Duration::from_secs(2),
        on: CommandPlace::Here,
    }
}

/// A plain window whose second and later tabs run nothing.
fn plain(c: Config) -> TerminalWindow {
    let mut w = local_window(c.clone());
    let engine = crate::apply::engine_config(&c, crabitty_vt_core::Size::new(80, 24));
    w.set_pane_spawner(Box::new(move |_| {
        Ok(Pane::message("", "test", engine.clone(), Arc::new(NoWake)))
    }));
    w
}

fn new_tab(w: &mut TerminalWindow, host: &mut dyn Host) {
    w.perform(host, &crabitty_config::ActionRef::parse("new_tab").unwrap())
        .expect("a new tab");
}

fn click(w: &mut TerminalWindow, host: &mut dyn Host, x: f64, y: f64) {
    for kind in [
        MouseInputKind::Press(MouseButton::Left),
        MouseInputKind::Release(MouseButton::Left),
    ] {
        w.handle_input(
            host,
            crate::InputEvent::Mouse(MouseInput {
                kind,
                x,
                y,
                mods: Modifiers::NONE,
                clicks: 1,
            }),
        );
    }
}

/// The middle of the bar's segment whose hit is `want`, and its place.
fn segment_of(w: &TerminalWindow, want: &BarHit) -> (usize, f64, f64) {
    let line = w.bar_line().expect("the bar shows");
    let layout = w.bar_layout().expect("the bar shows");
    let i = line
        .segments()
        .position(|s| s.hit == *want && s.width > 0)
        .unwrap_or_else(|| panic!("no segment for {want:?} in {line:?}"));
    let r = layout.segments[i];
    (
        i,
        f64::from(r[0]) + f64::from(r[2]) / 2.0,
        f64::from(r[1]) + f64::from(r[3]) / 2.0,
    )
}

/// What the link was asked for figures.
#[derive(Default)]
struct StatsLog {
    asked: Vec<StatsSpec>,
    ended: usize,
    /// The daemon is older: it cannot take the request.
    older: bool,
}

/// [`FakeLink`] that also takes requests for figures.
#[derive(Clone, Default)]
struct StatsLink {
    inner: FakeLink,
    log: Arc<Mutex<StatsLog>>,
}

impl StatsLink {
    fn asked(&self) -> Vec<StatsSpec> {
        self.log.lock().unwrap().asked.clone()
    }
    fn ended(&self) -> usize {
        self.log.lock().unwrap().ended
    }
}

impl SessionLink for StatsLink {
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
    fn admin(&self) -> bool {
        self.inner.admin()
    }
    fn guest_of(&self) -> Option<String> {
        self.inner.guest_of()
    }
    fn stats_subscribe(&self, spec: StatsSpec) -> Result<(), CallRefused> {
        let mut log = self.log.lock().unwrap();
        if log.older {
            return Err(CallRefused::Unsupported);
        }
        log.asked.push(spec);
        Ok(())
    }
    fn stats_unsubscribe(&self) {
        self.log.lock().unwrap().ended += 1;
    }
}

/// A session window of `config` on `link`, 1000 × 700, its split
/// session laid out.
fn session_window(config: Config, link: Box<dyn SessionLink>) -> (TerminalWindow, TestHost) {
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
        width: 1000,
        height: 700,
        scale: Scale(1.0),
    };
    let pane = TerminalWindow::session_placeholder(&config, "Connecting", Arc::new(NoWake));
    let renderer = Renderer::new(fonts, crate::apply::render_options(&config), surface);
    let mut w = TerminalWindow::new(config, pane, renderer);
    w.disable_discovery();
    let mut host = TestHost::default();
    w.attach_session(&mut host, link);
    (w, host)
}

/// A session window on a [`StatsLink`], its layout arrived.
fn stats_window(config: Config) -> (TerminalWindow, TestHost, StatsLink) {
    let link = StatsLink::default();
    let (mut w, mut host) = session_window(config, Box::new(link.clone()));
    let (l, _, _) = split_layout();
    link.inner.push(layout_update(l, 1));
    link.inner.push(SessionUpdate::Size {
        cols: 80,
        rows: 24,
        policy: SizePolicy::Smallest,
    });
    w.on_wake(&mut host, Instant::now());
    (w, host, link)
}

/// The panes' area as it was made before the status bar: below the strip,
/// above the tray band.
fn old_content(strip: u32, tray: u32, width: u32, height: u32) -> [u32; 4] {
    [0, strip, width, height.saturating_sub(strip + tray)]
}

// ------------------------------------------------------- off is as before

/// Broken, this shows the window with `show = "off"` (the default) moved
/// by the bar's code: a pane area, a tray band, the overview's area or a
/// strip status list that is not what it was before the bar existed, a
/// bar item drawn, or a hit that lands elsewhere.
#[test]
fn off_leaves_every_band_as_it_was() {
    for show in [TabBarMode::Auto, TabBarMode::Always, TabBarMode::Never] {
        for caption in [CaptionMode::System, CaptionMode::Drawn] {
            for fullscreen in [false, true] {
                let mut c = Config::default();
                c.tabs.show = show;
                // Lists that would move the label and the plugins: off,
                // they change nothing.
                c.status_bar.left = items(&["session", "plugins", "cpu", "time"]);
                assert_eq!(c.status_bar.show, BarShow::Off);
                let mut w = plain(c);
                let mut host = TestHost::default();
                w.set_caption_mode(&mut host, caption);
                w.set_fullscreen(&mut host, fullscreen);
                let g = w.renderer.geometry();
                let (width, height) = (g.surface.width, g.surface.height);
                for tabs in 1..=3 {
                    for tasks in 0..=2 {
                        let strip = w.strip_height_for(tabs);
                        let tray = w.tray_height_for(tasks);
                        let b = w.bands_for(tabs, tasks);
                        assert_eq!(
                            b,
                            Bands {
                                strip,
                                bar_top: 0,
                                bar_bottom: 0,
                                tray,
                            }
                        );
                        assert_eq!(
                            b.content(width, height),
                            old_content(strip, tray, width, height)
                        );
                        assert_eq!(
                            b.tray_band(width, height),
                            (tray > 0).then(|| [0, height.saturating_sub(tray), width, tray])
                        );
                        assert_eq!(
                            b.between_bars(width, height),
                            [0, strip, width, height.saturating_sub(strip)]
                        );
                        assert_eq!(b.bar(width, height), None);
                    }
                }
                // The live window: its pane area, its layout, its strip.
                for _ in 0..2 {
                    assert_eq!(
                        w.content_bounds(),
                        old_content(w.strip_height_now(), w.tray_height_now(), width, height)
                    );
                    let mut s = w.session_status();
                    s.extend(w.status_chrome());
                    assert_eq!(w.chrome_model().status, s);
                    assert_eq!(w.strip_state(), w.chrome_state);
                    assert!(w.bar_items().is_empty());
                    assert_eq!(w.bar_height_now(), 0);
                    // The strip's rows and one row of the panes.
                    for y in (0..60).step_by(3).chain([300, height - 2]) {
                        for x in (0..width).step_by(17) {
                            let (x, y) = (f64::from(x), f64::from(y));
                            let old = if w.strip_height_now() == 0 {
                                ChromeHit::Client
                            } else {
                                w.strip_layout().hit(x, y)
                            };
                            assert_eq!(w.chrome_hit(x, y), old, "{x} {y}");
                        }
                    }
                    let (changed, wake) = w.bar_frame(Instant::now());
                    assert!(!changed);
                    assert_eq!(wake, None);
                    new_tab(&mut w, &mut host);
                }
                w.shutdown();
            }
        }
    }
}

/// Broken, this shows a window with the bar off drawn differently,
/// pixel for pixel, because of what its lists hold, or asking to be drawn
/// again for its time item.
#[test]
fn off_draws_the_same_frame_whatever_the_lists_hold() {
    let mut w = plain(Config::default());
    let mut host = TestHost::default();
    new_tab(&mut w, &mut host);
    let mut backend = crabitty_render::SoftBackend::new();
    let mut draw = |w: &mut TerminalWindow| {
        let mut img = crabitty_render::Image::new(1, 1);
        let report = w.render(&mut backend, &mut img, Instant::now()).unwrap();
        (img.pixels, report.wake_at.is_some())
    };
    let before = draw(&mut w);
    let mut listed = Config::default();
    listed.status_bar.left = items(&["session", "time", "cpu", "plugins"]);
    listed.status_bar.right = items(&["date", "memory"]);
    reload(&mut w, &mut host, listed);
    assert!(!w.bar_samples_locally());
    assert_eq!(draw(&mut w), before);
    w.shutdown();
}

/// Broken, this shows a session window with the bar off losing its
/// strip (it always shows the label there).
#[test]
fn off_keeps_a_session_windows_strip() {
    let mut c = Config::default();
    c.status_bar.left = items(&["session"]);
    let (w, _host, _link) = stats_window(c);
    assert!(w.strip_height_now() > 0);
    // The model adds the room the label keeps; the rest is the label.
    let shown = crate::chrome::StatusChrome {
        min_width: 0,
        ..w.chrome_model().status[0].clone()
    };
    assert_eq!(shown, w.session_status()[0]);
}

// ---------------------------------------------------------------- geometry

/// Broken, this shows a top bar that is not right under the strip, a
/// bottom bar that is not the window's last row with the tray above it,
/// or a pane area that overlaps either.
#[test]
fn top_and_bottom_bars_take_their_rows() {
    let bar = crate::chrome::px(crate::chrome::metrics::BAR_HEIGHT, 1.0);
    // Top, one tab: no strip, the bar first.
    let mut w = plain(bar_config(BarShow::Top, &["session"], &[]));
    let mut host = TestHost::default();
    let (width, height) = (800, 600);
    let b = w.bands();
    assert_eq!(b.strip, 0);
    assert_eq!(b.bar(width, height), Some([0, 0, width, bar]));
    assert_eq!(w.content_bounds(), [0, bar, width, height - bar]);
    // Two tabs: the strip, then the bar.
    new_tab(&mut w, &mut host);
    let strip = w.strip_height_now();
    assert!(strip > 0);
    assert_eq!(w.bands().bar(width, height), Some([0, strip, width, bar]));
    assert_eq!(
        w.content_bounds(),
        [0, strip + bar, width, height - strip - bar]
    );
    w.shutdown();

    // Bottom, with a tray: the tray right above the bar.
    let mut w = plain(bar_config(BarShow::Bottom, &["session"], &[]));
    let b = w.bands_for(1, 1);
    assert!(b.tray > 0);
    assert_eq!(b.bar(width, height), Some([0, height - bar, width, bar]));
    assert_eq!(
        b.tray_band(width, height),
        Some([0, height - bar - b.tray, width, b.tray])
    );
    assert_eq!(
        b.content(width, height),
        [0, 0, width, height - bar - b.tray]
    );
    // The overview fills what the bars leave, the tray's band included.
    assert_eq!(b.between_bars(width, height), [0, 0, width, height - bar]);
    w.shutdown();
}

/// Broken, this shows the bar hidden in full screen (it stays, as a
/// terminal multiplexer's does) or a drawn caption kept there.
#[test]
fn full_screen_keeps_the_bar() {
    let mut w = plain(bar_config(BarShow::Top, &["session"], &[]));
    let mut host = TestHost::default();
    w.set_caption_mode(&mut host, CaptionMode::Drawn);
    let bar = crate::chrome::px(crate::chrome::metrics::BAR_HEIGHT, 1.0);
    let strip = w.strip_height_now();
    assert!(strip > 0);
    assert_eq!(w.bands().bar_top, bar);
    w.set_fullscreen(&mut host, true);
    assert_eq!(
        w.strip_height_now(),
        0,
        "one tab, no caption in full screen"
    );
    assert_eq!(w.bands().bar_top, bar);
    assert_eq!(w.content_bounds()[1], bar);
    assert!(!w.single_view(), "the bar is chrome: no single view");
    w.shutdown();
}

/// Broken, this shows a session window whose label is in the bar still
/// forced to show its strip with one tab (`tabs.show = "auto"`), or one
/// whose label is not in the bar losing its strip.
#[test]
fn a_session_windows_strip_follows_tabs_show_once_the_label_is_in_the_bar() {
    let mut c = bar_config(BarShow::Bottom, &["session"], &[]);
    c.tabs.show = TabBarMode::Auto;
    let (w, _host, _link) = stats_window(c);
    assert_eq!(w.model.len(), 1);
    assert_eq!(w.strip_height_now(), 0);
    assert!(w.label_in_bar());
    // The label is not in the strip's list either.
    assert_eq!(w.strip_status_kept(), Some(Vec::new()));

    let c = bar_config(BarShow::Bottom, &["host"], &[]);
    let (w, _host, _link) = stats_window(c);
    assert!(w.strip_height_now() > 0, "the chip keeps the strip");
    assert_eq!(w.strip_status_kept(), None);
}

/// Broken, this shows the bar's rows left out of the size of the first
/// window, so its panes start one row short of the configured grid.
#[test]
fn the_first_window_is_sized_for_the_bar() {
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
    let mut startup = crate::Startup::load_from(crabitty_config::Sources::default(), None);
    let (_, off) = startup.surface_size_for(&fonts, Scale(1.0), CaptionMode::System);
    startup.config.status_bar.show = BarShow::Bottom;
    let (_, on) = startup.surface_size_for(&fonts, Scale(1.0), CaptionMode::System);
    assert_eq!(
        on,
        off + crate::chrome::px(crate::chrome::metrics::BAR_HEIGHT, 1.0)
    );
}

// -------------------------------------------------------------------- hits

/// Broken, this shows the bar's segments not hit (the click reaching the
/// pane below), its free room claimed as a segment, or the strip asked
/// first.
#[test]
fn the_bar_is_hit_first_and_its_free_room_is_the_clients() {
    let mut w = plain(bar_config(BarShow::Top, &["session"], &[]));
    let (i, x, y) = segment_of(&w, &BarHit::Session);
    assert_eq!(w.chrome_hit(x, y), ChromeHit::Bar(i));
    // The far right of the bar holds nothing.
    assert_eq!(w.chrome_hit(790.0, y), ChromeHit::Client);
    // Below the bar: a pane.
    assert_eq!(w.chrome_hit(400.0, 300.0), ChromeHit::Client);
    w.shutdown();
}

/// Broken, this shows the label in the bar without the label's tooltip
/// or menu, or a click on it doing nothing.
#[test]
fn the_label_in_the_bar_keeps_its_tooltip_and_menu() {
    let (mut w, mut host, _link) = stats_window(bar_config(BarShow::Top, &["session"], &[]));
    let (i, x, y) = segment_of(&w, &BarHit::Session);
    assert_eq!(w.chrome_tooltip(ChromeHit::Bar(i)), Some(w.chip_tooltip()));
    click(&mut w, &mut host, x, y);
    assert_eq!(host.menus.last(), Some(&w.chip_menu()));
    w.shutdown();

    // A plain window's label: its name, its tooltip, its menu.
    let mut w = plain(bar_config(BarShow::Bottom, &["session"], &[]));
    let mut host = TestHost::default();
    let line = w.bar_line().unwrap();
    assert!(line.segments().any(|s| s.text == w.window_name()));
    let (i, x, y) = segment_of(&w, &BarHit::Session);
    assert_eq!(w.chrome_tooltip(ChromeHit::Bar(i)), Some(w.chip_tooltip()));
    click(&mut w, &mut host, x, y);
    assert_eq!(host.menus.last(), Some(&w.chip_menu()));
    w.shutdown();
}

/// Broken, this shows a selection that never ends when the button is let
/// go over the bar: the bar takes the release, the pane keeps selecting,
/// and the bar's item acts on a click that began in a pane.
#[test]
fn a_drag_that_began_in_a_pane_ends_over_the_bar() {
    let mut w = plain(bar_config(BarShow::Top, &["session"], &[]));
    let mut host = TestHost::default();
    let (_, x, y) = segment_of(&w, &BarHit::Session);
    let send = |w: &mut TerminalWindow, host: &mut TestHost, kind, x: f64, y: f64| {
        w.handle_input(
            host,
            crate::InputEvent::Mouse(MouseInput {
                kind,
                x,
                y,
                mods: Modifiers::NONE,
                clicks: 1,
            }),
        );
    };
    send(
        &mut w,
        &mut host,
        MouseInputKind::Press(MouseButton::Left),
        400.0,
        300.0,
    );
    assert!(w.mouse.selecting.is_some(), "the press starts a selection");
    send(&mut w, &mut host, MouseInputKind::Motion, x, y);
    send(
        &mut w,
        &mut host,
        MouseInputKind::Release(MouseButton::Left),
        x,
        y,
    );
    assert!(w.mouse.selecting.is_none(), "the release ends it");
    assert!(host.menus.is_empty(), "the bar's item was not clicked");
    w.shutdown();
}

/// Broken, this shows a click on a tab in the bar not selecting it.
#[test]
fn a_tab_in_the_bar_selects_its_tab() {
    let mut w = plain(bar_config(BarShow::Bottom, &[], &[]));
    let mut host = TestHost::default();
    new_tab(&mut w, &mut host);
    let tabs: Vec<TabId> = w.tabs();
    assert_eq!(w.active_tab(), tabs[1]);
    let (_, x, y) = segment_of(&w, &BarHit::Tab(0));
    click(&mut w, &mut host, x, y);
    assert_eq!(w.active_tab(), tabs[0]);
    w.shutdown();
}

/// Broken, this shows a command's item without its whole last output as
/// its tooltip.
#[test]
fn a_command_item_shows_its_output_as_its_tooltip() {
    let mut c = bar_config(BarShow::Bottom, &["cmd:near"], &[]);
    c.status_bar.command = vec![here("near")];
    let mut w = plain(c);
    let long = "x".repeat(150);
    w.set_bar_command_line("near", &long);
    let (i, _, _) = segment_of(&w, &BarHit::Command("near".into()));
    let line = w.bar_line().unwrap();
    assert!(line.segments().nth(i).unwrap().text.chars().count() < 150);
    assert_eq!(w.chrome_tooltip(ChromeHit::Bar(i)), Some(long));
    w.shutdown();
}

// ----------------------------------------------------------------- figures

/// Broken, this shows a session window that never asks its daemon for
/// figures, asks when no list holds one, keeps asking once the bar is
/// hidden or the window detached, or does not ask again for a changed
/// set of disks.
#[test]
fn a_session_window_asks_while_shown_and_stops_on_hide_detach_and_reload() {
    // No figure listed: nothing asked.
    let (mut w, _host, link) = stats_window(bar_config(BarShow::Top, &["session"], &[]));
    assert!(link.asked().is_empty());
    w.shutdown();
    assert_eq!(link.ended(), 0);

    let c = bar_config(BarShow::Top, &["session"], &["cpu", "disk:/"]);
    let (mut w, mut host, link) = stats_window(c.clone());
    let asked = link.asked();
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert!(asked[0].what.cpu);
    assert_eq!(asked[0].disks, ["/"]);
    assert_eq!(asked[0].every_ms, 2000);
    // Asked once, not at every wake.
    w.on_wake(&mut host, Instant::now());
    assert_eq!(link.asked().len(), 1);

    // Hidden: the request ends.
    let mut off = c.clone();
    off.status_bar.show = BarShow::Off;
    reload(&mut w, &mut host, off);
    assert_eq!(link.ended(), 1);
    // Shown again: asked again.
    reload(&mut w, &mut host, c.clone());
    assert_eq!(link.asked().len(), 2);
    // Another disk: asked again for it.
    let other = bar_config(BarShow::Top, &["session"], &["cpu", "disk:/home"]);
    reload(&mut w, &mut host, other);
    assert_eq!(link.asked().last().unwrap().disks, ["/home"]);
    // Detached: the request ends.
    w.detach_session();
    w.on_wake(&mut host, Instant::now());
    assert_eq!(link.ended(), 2);
    w.shutdown();
    assert_eq!(link.ended(), 2, "ended once");
}

fn reload(w: &mut TerminalWindow, host: &mut TestHost, c: Config) {
    w.config_reloaded(
        host,
        crabitty_config::ReloadEvent::Applied {
            config: Box::new(c),
            changes: Vec::new(),
            warnings: Vec::new(),
        },
    );
}

/// Broken, this shows the daemon's sample not reaching the bar, or a
/// sample nobody asked for shown.
#[test]
fn the_daemons_sample_reaches_the_bar() {
    let c = bar_config(BarShow::Bottom, &[], &["memory"]);
    let (mut w, mut host, link) = stats_window(c);
    let sample = Sample {
        memory: Some(Space::new(100, 25)),
        ..Sample::default()
    };
    link.inner
        .push(SessionUpdate::HostStats(Box::new(HostFigures {
            at_ms: 1,
            sample: sample.clone(),
            commands: Vec::new(),
        })));
    w.on_wake(&mut host, Instant::now());
    assert_eq!(w.bar_figures(), &BarFigures::Sample(sample));
    let line = w.bar_line().unwrap();
    assert!(line.segments().any(|s| s.text == "mem 75%"), "{line:?}");
    w.shutdown();
}

/// Broken, this shows a daemon putting a line under a name the window
/// never asked it for: over the line of a command this computer runs, or
/// under names without end.
#[test]
fn the_daemon_fills_only_the_commands_it_was_asked_for() {
    let mut c = bar_config(BarShow::Bottom, &["cmd:far", "cmd:near"], &[]);
    c.status_bar.command = vec![
        BarCommand {
            on: CommandPlace::Session,
            argv: Vec::new(),
            ..here("far")
        },
        // Names nothing to run, so no run of it answers during the test.
        BarCommand {
            argv: Vec::new(),
            ..here("near")
        },
    ];
    let (mut w, mut host, link) = stats_window(c);
    w.set_bar_command_line("near", "mine");
    link.inner
        .push(SessionUpdate::HostStats(Box::new(HostFigures {
            at_ms: 1,
            sample: Sample::default(),
            commands: vec![
                ("far".into(), "theirs".into()),
                ("near".into(), "not theirs to set".into()),
                ("other".into(), "never asked".into()),
            ],
        })));
    w.on_wake(&mut host, Instant::now());
    assert_eq!(w.bar_command_line("far"), Some("theirs"));
    assert_eq!(w.bar_command_line("near"), Some("mine"));
    assert_eq!(w.bar_command_line("other"), None);
    w.shutdown();
}

/// Broken, this shows an older daemon's window falling back to this
/// computer's figures or to nothing said, instead of `–` with the reason.
#[test]
fn an_older_daemon_shows_missing_figures_with_the_reason() {
    let link = StatsLink::default();
    link.log.lock().unwrap().older = true;
    let (mut w, mut host) = session_window(
        bar_config(BarShow::Bottom, &[], &["cpu"]),
        Box::new(link.clone()),
    );
    w.on_wake(&mut host, Instant::now());
    assert_eq!(w.bar_figures(), &BarFigures::OlderDaemon);
    assert!(!w.bar_samples_locally());
    let line = w.bar_line().unwrap();
    let cpu = line
        .segments()
        .find(|s| s.item == BarItem::Cpu)
        .expect("the cpu item");
    assert_eq!(cpu.text, NO_FIGURE);
    assert_eq!(cpu.tooltip.as_deref(), Some(OLDER_DAEMON_TOOLTIP));
    // Not asked again at every wake.
    w.on_wake(&mut host, Instant::now());
    assert!(link.asked().is_empty());
    w.shutdown();

    // The scripted link has no figures at all: the same.
    let fake = FakeLink::default();
    let (mut w, mut host) =
        session_window(bar_config(BarShow::Bottom, &[], &["cpu"]), Box::new(fake));
    w.on_wake(&mut host, Instant::now());
    assert_eq!(w.bar_figures(), &BarFigures::OlderDaemon);
    w.shutdown();
}

/// Broken, this shows another account's session asked for a folder or a
/// command, or a read-only attachment running commands.
#[test]
fn another_accounts_session_gets_no_disks_and_no_commands() {
    let mut c = bar_config(
        BarShow::Bottom,
        &[],
        &["cpu", "disk:/", "cmd:far", "cmd:near"],
    );
    c.status_bar.command = vec![
        BarCommand {
            name: "far".into(),
            argv: Vec::new(),
            command: None,
            shell: false,
            interval: crabitty_config::units::Duration::from_secs(10),
            timeout: crabitty_config::units::Duration::from_secs(2),
            on: CommandPlace::Session,
        },
        here("near"),
    ];
    let link = StatsLink::default();
    link.inner.with(|s| s.guest_of = Some("dana".into()));
    let (mut w, mut host) = session_window(c.clone(), Box::new(link.clone()));
    let (runner, runs) = counting();
    w.set_bar_runner(runner);
    w.on_wake(&mut host, Instant::now());
    let asked = link.asked();
    assert_eq!(asked.len(), 1);
    assert!(asked[0].what.cpu);
    assert!(asked[0].disks.is_empty());
    assert!(asked[0].commands.is_empty());
    assert_eq!(w.bar_runs(), 0);
    assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 0);
    w.shutdown();

    // Own session, read-only: figures, no commands of either kind.
    let link = StatsLink::default();
    link.inner.with(|s| {
        s.info = Some(info(
            Role::ReadOnly,
            ViewMode::Follow,
            ConnectionState::Connected { screen_mode: false },
        ));
    });
    let (mut w, mut host) = session_window(c.clone(), Box::new(link.clone()));
    w.on_wake(&mut host, Instant::now());
    let asked = link.asked();
    assert_eq!(asked[0].disks, ["/"]);
    assert!(asked[0].commands.is_empty());
    assert_eq!(w.bar_runs(), 0);
    w.shutdown();

    // Own session, read-write: the daemon's command by name.
    let link = StatsLink::default();
    let (mut w, mut host) = session_window(c, Box::new(link.clone()));
    w.set_bar_runner(counting().0);
    w.on_wake(&mut host, Instant::now());
    assert_eq!(link.asked()[0].commands, ["far"]);
    assert_eq!(w.bar_runs(), 1, "the local one runs here");
    w.shutdown();
}

fn counting() -> (Runner, Arc<std::sync::atomic::AtomicUsize>) {
    let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let m = n.clone();
    let r: Runner = Arc::new(move |_: &Spec, _: Duration| {
        m.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(Output {
            line: "42".into(),
            end: End::Exited(Some(0)),
            pid: 1,
        })
    });
    (r, n)
}

/// Broken, this shows a plain window reading this computer's figures when
/// no list holds one, or not reading them when one does, or its wish kept
/// after the window closed.
#[test]
fn a_plain_window_samples_here_only_while_a_figure_shows() {
    let disk = Sample {
        disks: vec![Disk {
            path: "/".into(),
            space: Some(Space::new(1000, 250)),
        }],
        ..Sample::default()
    };
    let hub = Hub::new(Source::Fixed(disk));
    let mut w = plain(bar_config(BarShow::Bottom, &["session"], &[]));
    w.set_bar_hub(hub.clone());
    let mut host = TestHost::default();
    w.on_wake(&mut host, Instant::now());
    assert!(!w.bar_samples_locally());
    assert!(!hub.sampling());
    w.shutdown();

    let mut w = plain(bar_config(BarShow::Bottom, &["session"], &["disk:/"]));
    w.set_bar_hub(hub.clone());
    w.on_wake(&mut host, Instant::now());
    assert!(w.bar_samples_locally());
    assert!(hub.wait_samples(1, Duration::from_secs(10)));
    w.on_wake(&mut host, Instant::now());
    let line = w.bar_line().unwrap();
    assert!(
        line.segments()
            .any(|s| s.item == BarItem::Disk("/".into()) && s.text != NO_FIGURE),
        "{line:?}"
    );
    // Hidden by a reload: the wish goes, and the thread with it.
    let mut off = bar_config(BarShow::Off, &["session"], &["disk:/"]);
    off.window.padding = 0;
    reload(&mut w, &mut host, off);
    assert!(!w.bar_samples_locally());
    assert!(hub.wait_idle(Duration::from_secs(10)));
    w.shutdown();
}

/// Broken, this shows the shared sampler's thread left running with no
/// window wishing, a sample not reaching its window, or a disk named by
/// the item lost on the way (`~` read as the home folder).
#[test]
fn the_shared_sampler_runs_only_while_wished_for() {
    // Without a home folder `~` is a folder named so.
    let (named, read) = match super::title::home_dir() {
        Some(home) => ("~", home),
        None => ("/", "/".to_owned()),
    };
    let hub = Hub::new(Source::Fixed(Sample {
        disks: vec![Disk {
            path: read.into(),
            space: Some(Space::new(10, 5)),
        }],
        ..Sample::default()
    }));
    assert!(!hub.sampling());
    let ticket = hub.subscribe(
        crabitty_hoststat::What::NONE,
        vec![named.into()],
        Duration::from_secs(60),
        Arc::new(NoWake),
    );
    assert!(hub.sampling());
    assert!(hub.wait_samples(1, Duration::from_secs(10)));
    let s = ticket.take().expect("a sample");
    assert_eq!(s.disks.len(), 1);
    assert_eq!(s.disks[0].path, std::path::PathBuf::from(named));
    assert_eq!(s.disks[0].space, Some(Space::new(10, 5)));
    assert!(ticket.take().is_none(), "taken once");
    drop(ticket);
    assert!(hub.wait_idle(Duration::from_secs(10)));
}

// ------------------------------------------------------------------ waking

/// Broken, this shows a bar with no time item asking to be drawn again on
/// a timer (a wake for nothing), or one with a time item not asking at
/// the next minute.
#[test]
fn only_a_time_item_or_a_command_asks_for_a_frame_later() {
    let mut w = plain(bar_config(
        BarShow::Bottom,
        &["session", "host"],
        &["tray", "jobs"],
    ));
    let now = Instant::now();
    let (changed, wake) = w.bar_frame(now);
    assert!(changed, "the first frame draws the bar");
    assert_eq!(wake, None);
    let (changed, _) = w.bar_frame(now);
    assert!(!changed, "nothing changed");
    w.shutdown();

    let mut w = plain(bar_config(BarShow::Bottom, &["time"], &[]));
    // 12:00:15 UTC.
    w.set_bar_clock(43_215_000, Some(Arc::new(crate::shown_time::Zone::utc())));
    let (_, wake) = w.bar_frame(now);
    assert_eq!(wake, Some(now + Duration::from_secs(45)));
    w.shutdown();

    let mut c = bar_config(BarShow::Bottom, &["cmd:near"], &[]);
    c.status_bar.command = vec![here("near")];
    let mut w = plain(c);
    w.set_bar_runner(counting().0);
    let (_, wake) = w.bar_frame(now);
    assert_eq!(w.bar_runs(), 1);
    assert_eq!(wake, Some(now + Duration::from_secs(10)));
    w.shutdown();
}

/// Broken, this shows a window whose changed bar was not drawn yet (a
/// hidden window) starting commands or asking again and again, or a frame
/// not taking the wait away.
#[test]
fn a_changed_line_waits_for_its_frame() {
    let mut c = bar_config(BarShow::Bottom, &["cmd:near"], &[]);
    c.status_bar.command = vec![here("near")];
    let mut w = plain(c);
    let (runner, _) = counting();
    w.set_bar_runner(runner);
    let now = Instant::now();
    let later = now + Duration::from_secs(60);
    assert!(w.bar_wake(now), "nothing drawn yet: a frame is asked for");
    assert_eq!(w.bar_runs(), 1);
    // The run's line comes in while the frame is awaited; the command is
    // due again, but with no frame nothing starts.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !w.bar_line().unwrap().segments().any(|s| s.text == "42") {
        assert!(Instant::now() < deadline, "the run's line never came");
        assert!(w.bar_wake(later));
        std::thread::yield_now();
    }
    assert_eq!(w.bar_runs(), 1);
    // The frame comes: what is due starts, and the line is drawn.
    let (changed, _) = w.bar_frame(later);
    assert!(changed);
    assert_eq!(w.bar_runs(), 2);
    // The same line again: no frame asked for.
    assert!(!w.bar_wake(later));
    w.shutdown();
}

/// Broken, this shows the plugin segments kept in the strip once the bar
/// lists `plugins`, or a click on the strip's status items mapped to the
/// wrong item once some are in the bar.
#[test]
fn what_the_bar_shows_leaves_the_strip_and_strip_hits_keep_their_numbers() {
    let mut c = bar_config(BarShow::Top, &["session"], &["plugins"]);
    c.tabs.show = TabBarMode::Always;
    let mut w = plain(c);
    // The label gone; no plugin is running, so nothing else is listed.
    assert_eq!(w.strip_status_kept(), Some(Vec::new()));
    assert!(w.chrome_model().status.is_empty());
    w.shutdown();

    let mut c = bar_config(BarShow::Top, &["host"], &[]);
    c.tabs.show = TabBarMode::Always;
    let mut w = plain(c);
    assert_eq!(w.strip_status_kept(), None);
    assert_eq!(w.status_index_of_strip(0), 0);
    w.shutdown();
}

/// Broken, this shows the tabs of a session window missing from the bar
/// or a pane's own folder not shown as the overview shows folders.
#[test]
fn the_bar_shows_the_tabs_and_the_focused_panes_folder() {
    let Some(home) = super::title::home_dir() else {
        // Without a home folder there is nothing to show as `~`.
        return;
    };
    let folder_of = |w: &mut TerminalWindow| {
        let focused = w.focused_pane();
        if let Some(st) = w.panes.get_mut(&focused) {
            st.cwd = Some(crabitty_vt_core::term::WorkingDirectory {
                host: None,
                path: format!("{home}/src"),
            });
        }
        let line = w.bar_line().unwrap();
        assert!(line.segments().any(|s| s.hit == BarHit::Tab(0)), "{line:?}");
        line.segments()
            .find(|s| s.item == BarItem::Folder)
            .map(|s| s.text.clone())
    };
    // A plain window and a session of this computer: `~` for the home
    // folder, as the overview shows it.
    let mut w = plain(bar_config(BarShow::Bottom, &["folder"], &[]));
    assert_eq!(folder_of(&mut w).as_deref(), Some("~/src"));
    w.shutdown();
    let (mut w, _host, _link) = stats_window(bar_config(BarShow::Bottom, &["folder"], &[]));
    assert_eq!(folder_of(&mut w).as_deref(), Some("~/src"));
    w.shutdown();
    // A session on another computer (over SSH): the path whole.
    let link = StatsLink::default();
    link.inner.with(|s| {
        let mut i = info(
            Role::ReadWrite,
            ViewMode::Follow,
            ConnectionState::Connected { screen_mode: false },
        );
        i.alias = Some("far".into());
        s.info = Some(i);
    });
    let (mut w, mut host) = session_window(
        bar_config(BarShow::Bottom, &["folder"], &[]),
        Box::new(link),
    );
    w.on_wake(&mut host, Instant::now());
    assert_eq!(
        folder_of(&mut w).as_deref(),
        Some(format!("{home}/src").as_str())
    );
    w.shutdown();
}
