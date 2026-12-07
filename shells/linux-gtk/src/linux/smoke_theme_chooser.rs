//! Theme chooser smoke scenario: nothing of the chooser exists at
//! start-up; the "Choose Theme…" action opens the window and a second call
//! raises the same one; selecting a row changes the sample and writes
//! nothing; the buttons and the switch write `theme` to the config file as
//! a single name, as a dark and light pair, and as a single name again;
//! the search and the filter narrow the list; the keyboard moves through
//! it and Enter uses the theme; the settings window's Theme row opens the
//! chooser; the contrast slider redraws the sample and writes
//! `colors.minimum_contrast`; a theme with colours that are hard to read
//! says so under the sample. Every step prints a `smoke chooser_<step>`
//! line. With `SMOKE_SHOT_DIR` set, the window is saved as a picture with
//! a dark theme, with a light theme, with the switch on and with a search
//! typed.

use std::rc::Rc;

use crabitty_config::ActionRef;
use gtk4::prelude::*;

use super::super::settings_ui::find_named;
use super::super::theme_chooser::{self, Chooser, Filter, Press};
use super::super::window::Shell;
use super::daily::{clear_events, has_event, labels};
use super::{Lines, Plan, patient, say, sleep, tool, wait};

fn act(shell: &Rc<Shell>, id: &str) {
    shell.menu_chosen(ActionRef::parse(id).expect("action id"));
}

/// The config file's `theme` line, or nothing.
fn theme_line(plan: &Plan) -> String {
    plan.config
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|t| {
            t.lines()
                .find(|l| l.trim_start().starts_with("theme"))
                .map(str::to_owned)
        })
        .unwrap_or_default()
}

/// The config file's text.
fn file(plan: &Plan) -> String {
    plan.config
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_default()
}

/// Toplevel windows with the chooser's title.
fn chooser_windows() -> usize {
    gtk4::Window::list_toplevels()
        .iter()
        .filter_map(|w| w.downcast_ref::<gtk4::Window>())
        .filter(|w| w.title().as_deref() == Some("Themes"))
        .count()
}

/// Saves a PNG of the window as GTK renders it.
fn shot(window: &gtk4::Window, plan: &Plan, lines: &Lines, name: &str) {
    let Some(dir) = &plan.shots else { return };
    let paintable = gtk4::WidgetPaintable::new(Some(window));
    let snapshot = gtk4::Snapshot::new();
    paintable.snapshot(
        &snapshot,
        f64::from(window.width()),
        f64::from(window.height()),
    );
    let Some(node) = snapshot.to_node() else {
        say(lines, &format!("shot_{name}_error"), "no render node");
        return;
    };
    let Some(renderer) = window.native().and_then(|n| n.renderer()) else {
        say(lines, &format!("shot_{name}_error"), "no renderer");
        return;
    };
    let texture = renderer.render_texture(&node, None);
    let path = dir.join(format!("{name}.png"));
    match texture.save_to_png(&path) {
        Ok(()) => say(lines, &format!("shot_{name}"), path.display()),
        Err(e) => say(lines, &format!("shot_{name}_error"), e),
    }
}

pub(crate) async fn scenario(shell: Rc<Shell>, plan: Plan, lines: Lines) {
    let Some(app) = shell.app() else {
        say(&lines, "exiting", "");
        shell.window.close();
        return;
    };
    let with = |f: &dyn Fn(&Chooser) -> String| {
        app.theme_chooser
            .borrow()
            .as_ref()
            .map(f)
            .unwrap_or_default()
    };
    let window = || {
        app.theme_chooser
            .borrow()
            .as_ref()
            .map(|c| c.window.clone())
    };
    let applied = |name: &'static str| {
        let shell = shell.clone();
        async move {
            wait(patient(5), || {
                shell
                    .with_term(|t, _| format!("{:?}", t.config().theme).contains(name))
                    .unwrap_or(false)
            })
            .await
        }
    };

    // ---- start-up: the first frame is up and nothing of the chooser is.
    say(
        &lines,
        "chooser_start",
        format!(
            "built={} held={} windows={}",
            theme_chooser::built(),
            app.theme_chooser.borrow().is_some(),
            chooser_windows()
        ),
    );

    // ---- the action opens it; a second call raises the same window.
    clear_events(&shell);
    act(&shell, "choose_theme");
    let asked = wait(patient(3), || has_event(&shell, "open_theme_chooser")).await;
    let opened = wait(patient(5), || app.theme_chooser.borrow().is_some()).await;
    let first = window();
    let mapped = match &first {
        Some(w) => wait(patient(5), || w.is_mapped()).await,
        None => false,
    };
    say(
        &lines,
        "chooser_open",
        format!(
            "asked={asked} opened={opened} mapped={mapped} built={} title={}",
            theme_chooser::built(),
            first
                .as_ref()
                .and_then(|w| w.title())
                .map(|t| t.to_string())
                .unwrap_or_default()
        ),
    );
    let Some(win) = first else {
        say(&lines, "exiting", "");
        sleep(200).await;
        shell.window.close();
        return;
    };
    act(&shell, "choose_theme");
    sleep(500).await;
    say(
        &lines,
        "chooser_again",
        format!(
            "same={} built={} windows={}",
            window().as_ref() == Some(&win),
            theme_chooser::built(),
            chooser_windows()
        ),
    );

    // ---- the list: every theme under its heading, ours in use.
    let loaded = wait(patient(10), || with(&|c| c.loaded().to_string()) == "true").await;
    sleep(400).await;
    let mut text = Vec::new();
    labels(win.upcast_ref(), &mut text);
    let has = |s: &str| text.iter().any(|t| t == s);
    say(
        &lines,
        "chooser_list",
        format!(
            "loaded={loaded} rows={} marked={} selected={} own_heading={} family_heading={}",
            with(&|c| c.shown().len().to_string()),
            with(&|c| c.marked().join(",")),
            with(&|c| c.selected().unwrap_or_default()),
            has(crabitty_brand::PRODUCT_NAME),
            has("Catppuccin") && has("Solarized"),
        ),
    );

    shot(&win, &plan, &lines, "chooser-open");

    // ---- selecting changes the sample only.
    let dark = with(&|c| c.select("tokyo-night").to_string());
    sleep(500).await;
    shot(&win, &plan, &lines, "chooser-dark");
    let light = with(&|c| c.select("catppuccin-latte").to_string());
    sleep(500).await;
    shot(&win, &plan, &lines, "chooser-light");
    say(
        &lines,
        "chooser_select",
        format!(
            "dark={dark} light={light} selected={} named={:?} file_theme={:?}",
            with(&|c| c.selected().unwrap_or_default()),
            app.theme_chooser.borrow().as_ref().map(Chooser::named),
            theme_line(&plan)
        ),
    );

    // ---- "Use this theme" writes a single name.
    with(&|c| {
        c.press(Press::Single);
        String::new()
    });
    let saved = wait(patient(5), || {
        theme_line(&plan) == "theme = \"catppuccin-latte\""
    })
    .await;
    let live = applied("catppuccin-latte").await;
    sleep(900).await;
    say(
        &lines,
        "chooser_use",
        format!(
            "saved={saved} applied={live} marked={} status={:?} line={}",
            with(&|c| c.marked().join(",")),
            with(&|c| c.status()),
            theme_line(&plan)
        ),
    );

    // ---- the switch: the theme in use on its side, its partner on the
    // other; then a button for one mode.
    with(&|c| {
        c.set_follow(true);
        String::new()
    });
    let pair = wait(patient(5), || {
        let l = theme_line(&plan);
        l.contains("dark = \"catppuccin-mocha\"") && l.contains("light = \"catppuccin-latte\"")
    })
    .await;
    sleep(900).await;
    with(&|c| c.select("catppuccin-mocha").to_string());
    sleep(500).await;
    shot(&win, &plan, &lines, "chooser-follow");
    say(
        &lines,
        "chooser_follow",
        format!(
            "saved={pair} on={} cards={:?} line={}",
            with(&|c| c.follows().to_string()),
            app.theme_chooser.borrow().as_ref().map(Chooser::cards),
            theme_line(&plan)
        ),
    );
    with(&|c| {
        c.select("tokyo-night");
        c.press(Press::Dark);
        String::new()
    });
    let dark_saved = wait(patient(5), || {
        let l = theme_line(&plan);
        l.contains("dark = \"tokyo-night\"") && l.contains("light = \"catppuccin-latte\"")
    })
    .await;
    with(&|c| {
        c.select("tokyo-night-day");
        c.press(Press::Light);
        String::new()
    });
    let light_saved = wait(patient(5), || {
        let l = theme_line(&plan);
        l.contains("dark = \"tokyo-night\"") && l.contains("light = \"tokyo-night-day\"")
    })
    .await;
    let live = applied("tokyo-night").await;
    sleep(900).await;
    say(
        &lines,
        "chooser_modes",
        format!(
            "dark={dark_saved} light={light_saved} applied={live} cards={:?} marked={} line={}",
            app.theme_chooser.borrow().as_ref().map(Chooser::cards),
            with(&|c| c.marked().join(",")),
            theme_line(&plan)
        ),
    );

    // ---- the switch off: the theme shown, as a single name.
    with(&|c| {
        c.select("tokyo-night-storm");
        c.set_follow(false);
        String::new()
    });
    let single = wait(patient(5), || {
        theme_line(&plan) == "theme = \"tokyo-night-storm\""
    })
    .await;
    sleep(900).await;
    say(
        &lines,
        "chooser_single",
        format!(
            "saved={single} on={} marked={} line={}",
            with(&|c| c.follows().to_string()),
            with(&|c| c.marked().join(",")),
            theme_line(&plan)
        ),
    );

    // ---- search and filter.
    with(&|c| {
        c.set_search("tokyo");
        String::new()
    });
    sleep(600).await;
    shot(&win, &plan, &lines, "chooser-search");
    let found = with(&|c| c.shown().join(","));
    with(&|c| {
        c.set_filter(Filter::Light);
        String::new()
    });
    sleep(400).await;
    let found_light = with(&|c| c.shown().join(","));
    let moved = with(&|c| c.selected().unwrap_or_default());
    with(&|c| {
        c.set_search("no such theme");
        String::new()
    });
    sleep(400).await;
    let none = with(&|c| c.shown().len().to_string());
    let told = with(&|c| c.placeholder().unwrap_or_default()) == theme_chooser::NO_MATCH;
    with(&|c| {
        c.set_search("");
        c.set_filter(Filter::All);
        String::new()
    });
    sleep(400).await;
    say(
        &lines,
        "chooser_search",
        format!(
            "found={found} light={found_light} selected={moved} none={none} told={told} all={}",
            with(&|c| c.shown().len().to_string())
        ),
    );

    // ---- the keyboard (X11: real key events): typing searches, the
    // arrows move, Enter uses the theme.
    if !plan.wayland {
        let id = tool("xdotool", &["search", "--name", "^Themes$"])
            .await
            .ok()
            .and_then(|s| s.lines().next().map(str::to_owned));
        if let Some(id) = &id {
            let _ = tool("xdotool", &["windowfocus", "--sync", id]).await;
            sleep(300).await;
            let _ = tool("xdotool", &["type", "--delay", "30", "gruvbox"]).await;
            sleep(600).await;
            let typed = with(&|c| c.shown().join(","));
            let first = with(&|c| c.selected().unwrap_or_default());
            let _ = tool("xdotool", &["key", "Down"]).await;
            sleep(300).await;
            let down = with(&|c| c.selected().unwrap_or_default());
            let _ = tool("xdotool", &["key", "Up"]).await;
            sleep(300).await;
            let up = with(&|c| c.selected().unwrap_or_default());
            let _ = tool("xdotool", &["key", "Down"]).await;
            sleep(300).await;
            let _ = tool("xdotool", &["key", "Return"]).await;
            let entered = wait(patient(5), || {
                theme_line(&plan) == "theme = \"gruvbox-light\""
            })
            .await;
            let _ = tool("xdotool", &["key", "Escape"]).await;
            sleep(400).await;
            let cleared = with(&|c| c.shown().len().to_string());
            say(
                &lines,
                "chooser_keys",
                format!(
                    "typed={typed} first={first} down={down} up={up} entered={entered} \
                     cleared={cleared} open={}",
                    app.theme_chooser.borrow().is_some()
                ),
            );
        } else {
            say(&lines, "chooser_keys", "no-window");
        }
    }

    // ---- the window's look goes through the same path. Glass: the
    // slider shows what the window really has, and the window itself
    // turns to glass with the others.
    let picked = with(&|c| c.set_style("glass").to_string());
    let glass = wait(patient(5), || file(&plan).contains("style = \"glass\"")).await;
    let styled = wait(patient(5), || {
        super::super::window_style::installed().is_some_and(|c| c.glass)
    })
    .await;
    sleep(900).await;
    say(
        &lines,
        "chooser_glass",
        format!(
            "picked={picked} saved={glass} styled={styled} slider={}",
            with(&|c| c
                .opacity()
                .map_or_else(|| "none".into(), |(v, top)| format!("{v:.0}/{top:.0}")))
        ),
    );
    shot(&win, &plan, &lines, "chooser-glass");
    with(&|c| {
        c.set_opacity(85.0);
        String::new()
    });
    let opacity = wait(patient(5), || file(&plan).contains("opacity = 0.85")).await;
    sleep(900).await;
    say(
        &lines,
        "chooser_opacity",
        format!("saved={opacity} status={:?}", with(&|c| c.status())),
    );

    // ---- the minimum contrast: the slider starts at the setting, the
    // sample follows it at once and the value is saved when it rests.
    let start = with(&|c| format!("{:?}/{:?}", c.contrast(), c.contrast_text()));
    let sample = with(&|c| c.sample());
    with(&|c| {
        c.set_contrast(6.0);
        String::new()
    });
    let followed = !sample.is_empty() && with(&|c| c.sample()) != sample;
    // No line sets it yet (the file names it in a comment, as it names
    // every setting).
    let unsaved = !file(&plan)
        .lines()
        .any(|l| l.trim_start().starts_with("minimum_contrast"));
    let contrast = wait(patient(5), || {
        file(&plan).contains("minimum_contrast = 6.0")
    })
    .await;
    sleep(900).await;
    say(
        &lines,
        "chooser_contrast",
        format!(
            "start={start} followed={followed} unsaved={unsaved} saved={contrast} shown={} \
             status={:?}",
            with(&|c| format!("{:?}/{:?}", c.contrast(), c.contrast_text())),
            with(&|c| c.status())
        ),
    );
    shot(&win, &plan, &lines, "chooser-contrast");

    // ---- colours that are hard to read: a theme that has some says so
    // under the sample, the line follows the contrast slider, and the
    // default theme has no line.
    let weak = with(&|c| c.select("gruvbox-light").to_string());
    sleep(300).await;
    let told = with(&|c| format!("{:?}", c.hard_to_read()));
    with(&|c| {
        c.set_contrast(1.0);
        String::new()
    });
    let off = with(&|c| format!("{:?}", c.hard_to_read()));
    with(&|c| {
        c.set_contrast(6.0);
        String::new()
    });
    // The slider is back where it was; its save has passed.
    sleep(500).await;
    let plain = with(&|c| c.select(crabitty_config::model::DEFAULT_THEME).to_string());
    sleep(300).await;
    say(
        &lines,
        "chooser_hard_to_read",
        format!(
            "selected={weak} line={told} off={off} default={plain} default_line={}",
            with(&|c| format!("{:?}", c.hard_to_read()))
        ),
    );
    shot(&win, &plan, &lines, "chooser-hard-to-read");

    // ---- closing drops it; the settings row opens a new one.
    win.close();
    let closed = wait(patient(3), || app.theme_chooser.borrow().is_none()).await;
    sleep(300).await;
    say(
        &lines,
        "chooser_closed",
        format!("closed={closed} windows={}", chooser_windows()),
    );
    act(&shell, "open_settings");
    let settings = wait(patient(5), || app.settings.borrow().is_some()).await;
    sleep(600).await;
    let row = app
        .settings
        .borrow()
        .as_ref()
        .map(|s| {
            s.select_page("appearance");
            let title = s
                .row("theme")
                .and_then(|r| find_named(&r, "theme_title"))
                .and_then(|l| l.downcast::<gtk4::Label>().ok())
                .map(|l| l.text().to_string())
                .unwrap_or_default();
            let button = s
                .row("theme")
                .and_then(|r| find_named(&r, "choose_theme"))
                .and_then(|b| b.downcast::<gtk4::Button>().ok());
            let label = button
                .as_ref()
                .and_then(|b| b.label())
                .map(|l| l.to_string())
                .unwrap_or_default();
            if let Some(b) = &button {
                b.emit_clicked();
            }
            format!("title={title:?} button={label:?}")
        })
        .unwrap_or_default();
    let reopened = wait(patient(5), || app.theme_chooser.borrow().is_some()).await;
    let mapped = match window() {
        Some(w) => wait(patient(5), || w.is_mapped()).await,
        None => false,
    };
    say(
        &lines,
        "chooser_settings_row",
        format!(
            "settings={settings} {row} opened={reopened} mapped={mapped} built={}",
            theme_chooser::built()
        ),
    );
    // A dark and light pair shows both titles in the row, with the button.
    wait(patient(10), || with(&|c| c.loaded().to_string()) == "true").await;
    with(&|c| {
        c.set_follow(true);
        String::new()
    });
    let row_text = || {
        app.settings
            .borrow()
            .as_ref()
            .and_then(|s| s.row("theme"))
            .map(|r| {
                let title = find_named(&r, "theme_title")
                    .and_then(|l| l.downcast::<gtk4::Label>().ok())
                    .map(|l| l.text().to_string())
                    .unwrap_or_default();
                let button = find_named(&r, "choose_theme").is_some();
                format!("title={title:?} button={button}")
            })
            .unwrap_or_default()
    };
    let both = wait(patient(8), || row_text().contains("Dark: ")).await;
    say(
        &lines,
        "chooser_settings_pair",
        format!("shown={both} {} line={}", row_text(), theme_line(&plan)),
    );
    if let Some(w) = window() {
        w.close();
    }
    // Closing takes the window out of the application, so no borrow may
    // be held across it.
    let settings_window = app.settings.borrow().as_ref().map(|s| s.window.clone());
    if let Some(w) = settings_window {
        w.close();
    }
    sleep(300).await;

    say(&lines, "exiting", "");
    sleep(200).await;
    shell.window.close();
}
