//! The settings window against the real terminal window: the parent side
//! of the `settings` scenario (`src/linux/smoke_settings.rs`).
//!
//! Every run has a private root (home, every XDG folder, the runtime
//! folder) in a scratch directory; the run with a session daemon uses a
//! test daemon of this process with its own private folders, reached
//! through `<P>_SESSIOND_SOCKET`. Nothing reaches the user's session
//! daemon, configuration or desktop.

use std::os::unix::fs::DirBuilderExt as _;
use std::path::Path;

use crabitty_brand::{DIR_NAME, ENV_PREFIX};
use crabitty_core::settings::effect;
use crabitty_sessiond::testing::{TestDaemon, TestOptions};

use super::{CAGE, Run, XVFB, check_common, run_child_prepared, skip_unless, wayland_env, x11_env};

/// The cursor's colour the child looks for in the pixels
/// (`smoke_settings::CURSOR_COLOUR`).
const CURSOR_COLOUR: &str = "#ff00ff";

/// The plain window's first config: no blinking (stable pixels), plain
/// windows, the cursor in a colour nothing else has.
fn window_config() -> String {
    format!(
        "[sessiond]\ndefault_persistent = false\n\n[cursor]\nblink = false\n\n[colors]\ncursor = \"{CURSOR_COLOUR}\"\n"
    )
}

/// The settings window of a plain window, under a private X server.
///
/// Broken, this shows: the cursor still a block after Vertical bar or
/// Underline was chosen in Settings (as a person once saw it stay),
/// in the renderer or in the pixels; a row or a search hit on Linux for
/// "Option keys as Meta" (macOS) or "Backdrop material" (Windows); the
/// blur switch under glass without the sentence that glass always blurs;
/// the opacity row at 1 while the glass window shows 0.72; Open Config
/// File losing or changing one of the person's lines, or not adding the
/// key bindings.
#[test]
fn settings_window_under_xvfb() {
    if skip_unless(&["Xvfb", "xauth", "xdotool", "sh", "sleep"]) {
        return;
    }
    let mut env = x11_env();
    env.push(("SMOKE_SCENARIO", "settings".into()));
    env.push(("SMOKE_STEP", "window".into()));
    let run = run_child_prepared("settings-window-x11", XVFB, &env, &|dir: &Path| {
        let config = dir.join("config.toml");
        std::fs::write(&config, window_config()).expect("config");
        vec![("SMOKE_CONFIG", config.display().to_string())]
    });
    check_common(&run);
    assert_eq!(run.want("prompt"), "true");
    assert_eq!(run.want("settings_open"), "true");
    // The classifier itself: the default block, drawn focused.
    let start = run.want("settings_cursor_start");
    assert!(
        start.starts_with("renderer=Block/Block drawn=block("),
        "{start}"
    );
    for (value, debug) in [("bar", "Bar"), ("underline", "Underline")] {
        let line = run.want(&format!("settings_cursor_{value}"));
        assert!(
            line.starts_with(&format!(
                "chosen=true saved=true rendered=true renderer={debug}/{debug} drawn={value}("
            )),
            "the terminal draws the cursor shape chosen in Settings: {line}"
        );
    }
    assert_eq!(
        run.want("settings_other_systems"),
        "pages=true option_row=false backdrop_row=false \
         search Option=false/true backdrop=false/true blur=true/true",
        "no row and no search hit for a setting of another system; the search itself works"
    );
    assert_eq!(
        run.want("settings_hint"),
        "shell.program \u{b7} Default \u{b7} Applies to new tabs, windows and panes.",
        "the hint line is the one every system shows"
    );
    // The child compares the notes with the shared sentences
    // (`effect::BLUR_UNDER_GLASS`, `effect::OPACITY_UNDER_GLASS`).
    let glass = run.want("settings_glass");
    assert!(
        glass.starts_with("blur_note=true opacity_in_force=true shown=Some(\"0.72\") ")
            && glass.ends_with("opacity_note=true stored_untouched=true"),
        "with glass on, the blur row says so and the opacity row shows 0.72: {glass}"
    );
    assert_eq!(
        run.want("settings_open_config"),
        "clicked=true keybinds=true kept=true opened=true",
        "Open Config File adds the key bindings and keeps the person's lines: {:?}",
        run.line("settings_open_config_file")
    );
}

/// One run of the `settings` scenario's step `step` in a window that is a
/// session of a session daemon from an older build: the test daemon says
/// a version without a build stamp, as a daemon from before the stamp
/// does. Under a private X server, or with `wayland` under headless cage.
fn older_daemon_run(name: &str, wayland: bool, step: &str) -> Run {
    let td = match TestDaemon::start_with(TestOptions {
        app_version: Some("0.0.0".into()),
        ..TestOptions::default()
    }) {
        Ok(td) => td,
        Err(e) => panic!("the test daemon did not start: {e}"),
    };
    let socket_var: &'static str =
        Box::leak(format!("{ENV_PREFIX}_SESSIOND_SOCKET").into_boxed_str());
    let (wrapper, mut env) = if wayland {
        (CAGE, wayland_env())
    } else {
        (XVFB, x11_env())
    };
    env.push(("SMOKE_SCENARIO", "settings".into()));
    env.push(("SMOKE_STEP", step.into()));
    env.push(("SMOKE_CONNECTOR", "1".into()));
    env.push((socket_var, td.socket.display().to_string()));
    let run = run_child_prepared(name, wrapper, &env, &|dir: &Path| {
        // The product's own start reads the config folder: windows there
        // are sessions.
        let folder = dir.join("config").join(DIR_NAME);
        std::fs::create_dir_all(&folder).expect("config folder");
        let config = folder.join("config.toml");
        std::fs::write(
            &config,
            "[sessiond]\ndefault_persistent = true\n\n[cursor]\nblink = false\n",
        )
        .expect("config");
        let mut more = vec![("SMOKE_CONFIG", config.display().to_string())];
        if wayland {
            // The compositor's own runtime folder (its socket's path must
            // fit a socket address).
            let own = dir.join("cage");
            std::fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(&own)
                .expect("the compositor's runtime folder");
            more.push(("XDG_RUNTIME_DIR", own.display().to_string()));
        }
        more
    });
    drop(td);
    check_common(&run);
    let known = run.want("settings_daemon_known");
    assert_eq!(
        known, "true Some(TheirsOlder)",
        "the window knows its session daemon is older"
    );
    run
}

/// The bar that offers to update the older daemon, and the window after
/// it showed (`smoke_settings::bar_step`).
fn check_older_daemon_bar(run: &Run) {
    assert_eq!(
        run.want("settings_daemon_bar"),
        "shown=true buttons=Update now|Not now in_window=true framed=true filled=true \
         services=true gone=true",
        "the bar shows inside the window with its two buttons, and the window goes on working: \
         it draws again, its session has the window's size, the process's services started, \
         and Not now takes the bar away"
    );
}

/// The settings window of a window that is a session of a session daemon
/// from an older build, under a private X server.
///
/// Broken, this shows a setting the session daemon reads looking as if
/// a change of it reached the sessions, while the daemon is older than
/// this program; the note on a setting only the window reads; the
/// window not offering to update the daemon; or a window that stands
/// still once the bar with that offer showed.
#[test]
fn settings_with_an_older_session_daemon_under_xvfb() {
    if skip_unless(&["Xvfb", "xauth", "xdotool", "sh", "sleep"]) {
        return;
    }
    let run = older_daemon_run("settings-daemon-x11", false, "daemon");
    check_older_daemon_bar(&run);
    let note = run.want("settings_daemon_note");
    assert!(
        note.starts_with("opened=true older=true daemon_row=Some(")
            && note.contains(effect::DAEMON_OLDER)
            && note.ends_with("window_row=None"),
        "the daemon's row says the daemon is older; the window's row does not: {note}"
    );
    let offer = run.want("settings_daemon_offer");
    assert!(
        offer.starts_with("true show_offer Update now|Not now"),
        "the window offers to update the daemon: {offer}"
    );
}

/// A window that starts as a session of a session daemon from an older
/// build, under a Wayland compositor (headless cage, which gives the
/// window another size right after it opened, as a tiling desktop does).
///
/// Broken, this shows what a person saw on a tiling Wayland desktop
/// with a session daemon left running by an install: the window drawn
/// once in its first size and never again, typing and closing without
/// effect, and every further launch waiting for a process that no longer
/// answers. The bar was a pop-up surface then, shown within moments of
/// the window's first frame, and the toolkit waited for the compositor's
/// answer to it without running the main loop. A run that stands still
/// that way ends at the child's time limit.
#[test]
fn window_with_an_older_session_daemon_under_headless_cage() {
    if skip_unless(&["cage", "sh", "sleep", "kill"]) {
        return;
    }
    let run = older_daemon_run("settings-daemon-wl", true, "bar");
    check_older_daemon_bar(&run);
}
