//! The settings window against the real terminal window: what a person
//! changes there reaches what the terminal draws, settings of other
//! systems are not offered, and a row says why a setting has no effect
//! now. Every step prints a `smoke settings_<step>` line for
//! `tests/smoke/settings.rs`.
//!
//! `SMOKE_STEP`:
//! - `window` (a plain window): the cursor shape chosen in Settings, read
//!   from the renderer and from the pixels the terminal draws; no row and
//!   no search hit for the macOS and Windows settings; with glass on, the
//!   blur row's note and the opacity row's value in force; Open Config
//!   File on a six-line file.
//! - `daemon` (the window is a session of the parent's test daemon, which
//!   says it is from an older build): the bar that offers to update the
//!   daemon and the window after it showed (`bar_step`); a row the session
//!   daemon reads says so, and the window offers to update the daemon.
//! - `bar` (the same window): the bar and the window after it showed,
//!   without the settings window (under a Wayland compositor).

use std::rc::Rc;
use std::sync::Arc;

use crabitty_core::render::ViewKey;
use crabitty_core::settings::effect;
use crabitty_core::{InputEvent, LaunchOptions};
use gtk4::prelude::*;

use super::super::app::App;
use super::super::settings_ui::{Settings, find_named};
use super::super::window::Shell;
use super::super::{bridge, restore, waker};
use super::daily::{clear_events, events, has_event};
use super::{BASE_CONFIG, Frames, Lines, Plan, grid, patient, readback, say, sleep, wait};

/// The cursor's colour in this scenario: nothing else on screen has it.
pub(crate) const CURSOR_COLOUR: &str = "#ff00ff";

/// The lines of the file Open Config File is tried on: the person's own
/// six lines, which must stay as they are.
pub(crate) const SIX_LINES: [&str; 6] = [
    "# my own settings, kept as I wrote them",
    "[sessiond]",
    "default_persistent = false",
    "[cursor]",
    "blink = false",
    "shape = \"underline\"",
];

/// The start of the `daemon` step: the product's own (a window from no
/// command and no config option, which the configuration makes a session
/// of the session daemon). `None` for every other run.
pub(crate) fn start(
    plan: &Plan,
    waker: &Arc<waker::GlibWaker>,
) -> Option<(LaunchOptions, bridge::Prepared, restore::Start)> {
    let step = std::env::var("SMOKE_STEP");
    if plan.scenario != "settings" || !matches!(step.as_deref(), Ok("daemon" | "bar")) {
        return None;
    }
    let options = LaunchOptions::default();
    let startup = crabitty_core::Startup::load(&options);
    let prepared = bridge::prepare_from(startup, &options, &[], waker.clone());
    Some((options, prepared, restore::Start::none()))
}

pub(crate) async fn scenario(shell: Rc<Shell>, plan: Plan, frames: Frames, lines: Lines) {
    let prompt = wait(patient(15), || {
        grid(&shell)
            .iter()
            .any(|r| r.ends_with('$') || r.ends_with('#'))
    })
    .await;
    say(&lines, "prompt", prompt);
    if let Some(app) = shell.app() {
        match std::env::var("SMOKE_STEP").as_deref() {
            Ok("daemon") => {
                if daemon_known(&shell, &lines).await {
                    bar_step(&app, &shell, &frames, &lines).await;
                }
                daemon_step(&app, &shell, &lines).await;
            }
            Ok("bar") => {
                if daemon_known(&shell, &lines).await {
                    bar_step(&app, &shell, &frames, &lines).await;
                }
            }
            _ => window_step(&app, &shell, &plan, &lines).await,
        }
        let settings = app.settings.borrow().as_ref().map(|s| s.window.clone());
        if let Some(w) = settings {
            w.close();
        }
        sleep(200).await;
    }
    say(&lines, "exiting", "");
    leave(&shell);
}

/// Closes every window without a question (a session stays in the
/// daemon, which the parent ends).
fn leave(shell: &Rc<Shell>) {
    let shells = shell.app().map(|a| a.shells()).unwrap_or_default();
    for s in shells {
        s.with_term(|_, host| host.close(None));
    }
}

/// Runs `f` with the open settings window.
fn with_settings<R>(app: &App, f: impl FnOnce(&Settings) -> R) -> Option<R> {
    app.settings.borrow().as_ref().map(f)
}

/// Opens the settings window from `shell` and waits until it shows.
async fn open_settings(app: &Rc<App>, shell: &Rc<Shell>) -> bool {
    app.open_settings(shell);
    wait(patient(5), || {
        with_settings(app, |s| s.window.is_mapped()).unwrap_or(false)
    })
    .await
}

/// Shows the page that has the row of `path`; whether one has it.
fn show_row(s: &Settings, path: &str) -> bool {
    if s.row(path).is_some() {
        return true;
    }
    s.search("");
    for page in s.page_ids() {
        s.select_page(&page);
        if s.row(path).is_some() {
            return true;
        }
    }
    false
}

/// The config file's text.
fn file(plan: &Plan) -> String {
    plan.config
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_default()
}

/// Chooses the entry labelled `label` in the drop-down of `path`.
fn choose(app: &App, path: &str, label: &str) -> bool {
    with_settings(app, |s| {
        if !show_row(s, path) {
            return false;
        }
        let Some(d) = s
            .control(path)
            .and_then(|c| c.downcast::<gtk4::DropDown>().ok())
        else {
            return false;
        };
        let list = d.model().and_downcast::<gtk4::StringList>();
        let at =
            list.and_then(|l| (0..l.n_items()).find(|i| l.string(*i).as_deref() == Some(label)));
        match at {
            Some(i) => {
                d.set_selected(i);
                true
            }
            None => false,
        }
    })
    .unwrap_or(false)
}

/// The cursor shape the renderer draws for the window's one view while
/// its program has not chosen one, and the shape in its options.
fn renderer_shape(shell: &Rc<Shell>) -> String {
    shell
        .with_term(|t, _| {
            format!(
                "{:?}/{:?}",
                t.renderer().view_cursor_shape(ViewKey::PRIMARY),
                t.renderer().options().cursor_shape
            )
        })
        .unwrap_or_else(|| "busy".into())
}

/// What the terminal draws at its cursor, read from its pixels: the
/// pixels of [`CURSOR_COLOUR`] in the cursor's cell make a "block" (the
/// cell filled), a "bar" (a narrow column), an "underline" (a low line),
/// a "hollow" box (the outline of an unfocused window), or "none".
fn drawn_shape(shell: &Rc<Shell>) -> String {
    let rb = match readback(&shell.area) {
        Ok(rb) => rb,
        Err(e) => return format!("no-readback({e})"),
    };
    let Some((g, (col, row))) = shell.with_term(|t, _| {
        let c = t.pane().lock().cursor();
        (t.geometry(), (c.col, c.row))
    }) else {
        return "busy".into();
    };
    // The read-back is in logical pixels; the geometry in physical ones.
    let sx = rb.width as f64 / f64::from(g.surface.width.max(1));
    let sy = rb.height as f64 / f64::from(g.surface.height.max(1));
    let r = g.cell_rect(col, row);
    let x0 = (f64::from(r[0]) * sx).floor() as usize;
    let y0 = (f64::from(r[1]) * sy).floor() as usize;
    let x1 = ((f64::from(r[0] + r[2]) * sx).ceil() as usize).min(rb.width);
    let y1 = ((f64::from(r[1] + r[3]) * sy).ceil() as usize).min(rb.height);
    if x0 >= x1 || y0 >= y1 {
        return "outside".into();
    }
    let is_cursor = |p: [u8; 3]| p[0] > 200 && p[1] < 70 && p[2] > 200;
    let (mut lx, mut ly, mut hx, mut hy, mut n) = (usize::MAX, usize::MAX, 0, 0, 0usize);
    for y in y0..y1 {
        for x in x0..x1 {
            if is_cursor(rb.rgb[y * rb.width + x]) {
                lx = lx.min(x);
                ly = ly.min(y);
                hx = hx.max(x);
                hy = hy.max(y);
                n += 1;
            }
        }
    }
    if n == 0 {
        return "none".into();
    }
    let (cw, ch) = ((x1 - x0) as f64, (y1 - y0) as f64);
    let (w, h) = ((hx - lx + 1) as f64, (hy - ly + 1) as f64);
    let fill = n as f64 / (w * h);
    let shape = if w >= 0.6 * cw && h >= 0.6 * ch {
        if fill < 0.5 { "hollow" } else { "block" }
    } else if h >= 0.6 * ch && w <= 0.45 * cw {
        "bar"
    } else if w >= 0.6 * cw && h <= 0.45 * ch {
        "underline"
    } else {
        "unclear"
    };
    format!("{shape}({w}x{h} of {cw}x{ch})")
}

/// The terminal window has the keyboard focus as far as its drawing goes
/// (an unfocused cursor is a hollow box whatever its shape), and the
/// drawn shape, once it is `want` or after a few frames.
async fn focused_shape(shell: &Rc<Shell>, want: &str) -> String {
    shell.window.present();
    shell.with_term(|t, host| t.handle_input(host, InputEvent::Focus(true)));
    let mut seen = String::new();
    for _ in 0..20 {
        sleep(150).await;
        seen = drawn_shape(shell);
        if seen.starts_with(want) {
            break;
        }
    }
    seen
}

/// The `window` step.
async fn window_step(app: &Rc<App>, shell: &Rc<Shell>, plan: &Plan, lines: &Lines) {
    // The cursor shape: a block that stays after the bar and the
    // underline were chosen was seen once.
    let start = focused_shape(shell, "block").await;
    say(
        lines,
        "settings_cursor_start",
        format!("renderer={} drawn={start}", renderer_shape(shell)),
    );
    let opened = open_settings(app, shell).await;
    say(lines, "settings_open", opened);
    for (label, value, debug) in [
        ("Vertical bar", "bar", "Bar"),
        ("Underline", "underline", "Underline"),
    ] {
        let chosen = choose(app, "cursor.shape", label);
        let line = format!("shape = \"{value}\"");
        let saved = wait(patient(5), || file(plan).contains(&line)).await;
        let rendered = wait(patient(5), || {
            renderer_shape(shell) == format!("{debug}/{debug}")
        })
        .await;
        let drawn = focused_shape(shell, value).await;
        say(
            lines,
            &format!("settings_cursor_{value}"),
            format!(
                "chosen={chosen} saved={saved} rendered={rendered} renderer={} drawn={drawn}",
                renderer_shape(shell)
            ),
        );
        // Back to the settings window for the next choice.
        if let Some(w) = with_settings(app, |s| s.window.clone()) {
            w.present();
        }
        sleep(200).await;
    }

    // Settings that do nothing on Linux: no row on any page, no search hit.
    let other = |path: &str| {
        with_settings(app, |s| {
            s.search("");
            s.page_ids().iter().any(|p| {
                s.select_page(p);
                s.row(path).is_some()
            })
        })
        .unwrap_or(true)
    };
    let pages = with_settings(app, |s| s.page_ids().len()).unwrap_or(0);
    let option_row = other("window.option_as_meta");
    let backdrop_row = other("window.backdrop");
    let mut hits = Vec::new();
    for (query, path) in [
        ("Option", "window.option_as_meta"),
        ("backdrop", "window.backdrop"),
        ("blur", "window.blur"),
    ] {
        with_settings(app, |s| s.search(query));
        // The search field shows its results a moment after typing.
        let searched = wait(patient(3), || {
            with_settings(app, |s| s.heading() == "Search results").unwrap_or(false)
        })
        .await;
        let found = with_settings(app, |s| s.row(path).is_some()).unwrap_or(false);
        hits.push(format!("{query}={found}/{searched}"));
        with_settings(app, |s| s.search(""));
        wait(patient(3), || {
            with_settings(app, |s| s.heading() != "Search results").unwrap_or(false)
        })
        .await;
    }
    say(
        lines,
        "settings_other_systems",
        format!(
            "pages={} option_row={option_row} backdrop_row={backdrop_row} search {}",
            pages > 0,
            hits.join(" ")
        ),
    );

    // The hint line is the shared one: where the value comes from and
    // when a change applies.
    let hint = with_settings(app, |s| {
        show_row(s, "shell.program");
        s.hint("shell.program")
    })
    .flatten();
    say(
        lines,
        "settings_hint",
        hint.unwrap_or_else(|| "none".into()),
    );

    // Glass: blur has no effect (glass always blurs), and the opacity in
    // force is the glass default while the setting is 1.
    if let Some(p) = &plan.config {
        let _ = std::fs::write(
            p,
            format!(
                "{BASE_CONFIG}\n[colors]\ncursor = \"{CURSOR_COLOUR}\"\n\n[window]\nstyle = \"glass\"\n"
            ),
        );
    }
    let blur_note = wait(patient(5), || {
        with_settings(app, |s| {
            show_row(s, "window.blur");
            s.note("window.blur").as_deref() == Some(effect::BLUR_UNDER_GLASS)
        })
        .unwrap_or(false)
    })
    .await;
    let opacity = || {
        with_settings(app, |s| {
            show_row(s, "window.opacity");
            let shown = s
                .control("window.opacity")
                .and_then(|c| c.downcast::<gtk4::SpinButton>().ok())
                .map(|b| format!("{:.2}", b.value()));
            (shown, s.note("window.opacity"))
        })
        .unwrap_or_default()
    };
    let shown_in_force = wait(patient(5), || {
        opacity().0 == Some(format!("{:.2}", crabitty_core::apply::GLASS_OPACITY))
    })
    .await;
    let (shown, note) = opacity();
    let stored_untouched = !file(plan).contains("opacity");
    say(
        lines,
        "settings_glass",
        format!(
            "blur_note={blur_note} opacity_in_force={shown_in_force} shown={shown:?} \
             opacity_note={} stored_untouched={stored_untouched}",
            note.as_deref() == Some(effect::OPACITY_UNDER_GLASS)
        ),
    );

    // Open Config File on the person's six lines: the file gains the key
    // bindings and keeps the six lines as they are.
    if let Some(p) = &plan.config {
        let _ = std::fs::write(p, format!("{}\n", SIX_LINES.join("\n")));
    }
    // The rows follow the file first (the reload from the watcher).
    wait(patient(5), || {
        shell
            .with_term(|t, _| t.file_config().window.style)
            .is_some_and(|s| s == crabitty_config::model::WindowStyle::Solid)
    })
    .await;
    sleep(300).await;
    clear_events(shell);
    let clicked = with_settings(app, |s| {
        if !show_row(s, "keybinds") {
            return false;
        }
        let button = s
            .row("keybinds")
            .and_then(|r| find_named(&r, "open_config"))
            .and_then(|b| b.downcast::<gtk4::Button>().ok());
        match button {
            Some(b) => {
                b.emit_clicked();
                true
            }
            None => false,
        }
    })
    .unwrap_or(false);
    let filled = wait(patient(5), || {
        file(plan).lines().any(|l| l.trim() == "[keybinds]")
    })
    .await;
    let opened = wait(patient(3), || has_event(shell, "open_file")).await;
    let text = file(plan);
    // The six lines, unchanged and in their order, with lines added
    // between and after them only.
    let mut rest = text.lines();
    let kept = SIX_LINES
        .iter()
        .all(|want| rest.by_ref().any(|l| l == *want));
    say(
        lines,
        "settings_open_config",
        format!("clicked={clicked} keybinds={filled} kept={kept} opened={opened}"),
    );
    if !kept || !filled {
        say(lines, "settings_open_config_file", format!("{text:?}"));
    }
}

/// The `daemon` step.
/// Waits until the window knows its session daemon, and says how the
/// daemon's build stands to this program's.
async fn daemon_known(shell: &Rc<Shell>, lines: &Lines) -> bool {
    let state = || shell.with_term(|t, _| t.session_daemon_state()).flatten();
    let known = wait(patient(20), || state().is_some()).await;
    say(
        lines,
        "settings_daemon_known",
        format!("{known} {:?}", state().map(|(order, _)| order)),
    );
    known
}

/// The button labelled `label` in `w`.
fn button_of(w: &gtk4::Widget, label: &str) -> Option<gtk4::Button> {
    if let Some(b) = w.downcast_ref::<gtk4::Button>()
        && b.label().is_some_and(|l| l == label)
    {
        return Some(b.clone());
    }
    let mut c = w.first_child();
    while let Some(ch) = c {
        if let Some(b) = button_of(&ch, label) {
            return Some(b);
        }
        c = ch.next_sibling();
    }
    None
}

/// The labels of the buttons in `w`, in order.
fn button_labels(w: &gtk4::Widget, out: &mut Vec<String>) {
    if let Some(b) = w.downcast_ref::<gtk4::Button>() {
        out.push(b.label().map(|l| l.to_string()).unwrap_or_default());
        return;
    }
    let mut c = w.first_child();
    while let Some(ch) = c {
        button_labels(&ch, out);
        c = ch.next_sibling();
    }
}

/// The bar that offers to update the older daemon, and the window after
/// the bar showed. One line, `settings_daemon_bar`:
/// - `shown`, `buttons`: the bar is on screen, with its buttons;
/// - `in_window`: the bar is drawn by the window itself. A surface of its
///   own (a popover) is what once made the toolkit wait for the
///   compositor without running the main loop;
/// - `framed`: the terminal draws again after the bar showed;
/// - `filled`: the session has the size of the window (no part of the
///   window is left to the letterbox but what is smaller than two cells);
/// - `services`: the process started what follows its first frame (it
///   answers other launches and follows the config file);
/// - `gone`: "Not now" takes the bar away.
async fn bar_step(app: &Rc<App>, shell: &Rc<Shell>, frames: &Frames, lines: &Lines) {
    use super::super::offer_bar::bars_in;
    // The bar's two buttons, as the parent test reads them too.
    const UPDATE_NOW: &str = "Update now";
    const NOT_NOW: &str = "Not now";

    let bar = || {
        bars_in(shell)
            .into_iter()
            .find(|w| button_of(w, UPDATE_NOW).is_some())
    };
    let shown = wait(patient(10), || bar().is_some()).await;
    let mut buttons = Vec::new();
    if let Some(b) = bar() {
        button_labels(&b, &mut buttons);
    }
    let in_window = bar().is_some_and(|b| {
        b.native().is_some_and(|n| {
            n.upcast_ref::<gtk4::Widget>() == shell.window.upcast_ref::<gtk4::Widget>()
        })
    });
    let before = frames.borrow().len();
    shell.area.queue_render();
    let framed = wait(patient(5), || frames.borrow().len() > before).await;
    let filled = wait(patient(10), || {
        shell
            .with_term(|t, _| {
                let g = t.geometry();
                let (cw, ch) = (
                    u32::from(g.cell_width).max(1),
                    u32::from(g.cell_height).max(1),
                );
                t.session_size().is_some()
                    && t.session_letterbox()
                        .iter()
                        .all(|r| r[2] < 2 * cw || r[3] < 2 * ch)
            })
            .unwrap_or(false)
    })
    .await;
    let services = wait(patient(10), || app.services_started()).await;
    let gone = match bar().and_then(|b| button_of(&b, NOT_NOW)) {
        Some(b) => {
            b.emit_clicked();
            wait(patient(5), || bar().is_none()).await
        }
        None => false,
    };
    say(
        lines,
        "settings_daemon_bar",
        format!(
            "shown={shown} buttons={} in_window={in_window} framed={framed} filled={filled} \
             services={services} gone={gone}",
            buttons.join("|")
        ),
    );
    if !filled {
        let seen = shell.with_term(|t, _| (t.session_size(), t.session_letterbox()));
        say(lines, "settings_daemon_bar_sizes", format!("{seen:?}"));
    }
}

async fn daemon_step(app: &Rc<App>, shell: &Rc<Shell>, lines: &Lines) {
    let opened = open_settings(app, shell).await;
    let note = |path: &str| {
        with_settings(app, |s| {
            show_row(s, path);
            s.note(path)
        })
        .flatten()
    };
    let older = wait(patient(5), || {
        note("sessiond.exit_when_idle").is_some_and(|n| n.contains(effect::DAEMON_OLDER))
    })
    .await;
    say(
        lines,
        "settings_daemon_note",
        format!(
            "opened={opened} older={older} daemon_row={:?} window_row={:?}",
            note("sessiond.exit_when_idle"),
            note("font.size")
        ),
    );
    // The window's own notice of the older daemon: the bar with its two
    // buttons (never pressed here: the update would run a program).
    let offered = wait(patient(5), || has_event(shell, "show_offer")).await;
    let offers: Vec<String> = events(shell)
        .into_iter()
        .filter(|e| e.starts_with("show_offer"))
        .collect();
    say(
        lines,
        "settings_daemon_offer",
        format!("{offered} {}", offers.join(";")),
    );
}
