//! What the end-to-end test of the settings, appearance and window parts
//! (`tests/windows.rs`) reads and drives. The app never calls any of it.
//! Every function runs on the main thread (`testing::on_main`).

use super::{look, place, project, restore, settings, sys, themes, window};

/// Opens the settings window as Settings… does.
pub fn open_settings() {
    settings::open();
}

/// Whether the settings window is on screen, and the keys of the rows it
/// shows.
pub fn settings_rows() -> (bool, Vec<String>) {
    (settings::is_open(), settings::shown_paths())
}

/// Opens the theme chooser as Choose Theme… does.
pub fn open_themes() {
    themes::open();
}

/// Whether the chooser is on screen, and the names of the themes it lists.
pub fn themes_listed() -> (bool, Vec<String>) {
    (themes::is_open(), themes::shown())
}

/// Selects theme `name` in the chooser, as a click on its row does.
pub fn select_theme(name: &str) {
    themes::select_named(name);
}

/// The chooser's sample text and its line about hard-to-read colours.
pub fn theme_sample() -> (String, String) {
    themes::sample_text()
}

/// What window `key` shows: see-through, blurred, the window opaque to the
/// window server, and drawn as glass by the core.
pub fn look_of(key: u64) -> (bool, bool, bool, bool) {
    let shown = look::shown(key);
    let Some(c) = window::cell(key) else {
        return (false, false, true, false);
    };
    let opaque = super::controls::window_opaque(&c.window);
    let glass =
        window::with_shell(key, |s| s.terminal().is_some_and(|t| t.glass())).unwrap_or(false);
    (shown.translucent, shown.blur, opaque, glass)
}

/// The window's frame: bottom left corner and size, in screen points.
pub fn frame_of(key: u64) -> (f64, f64, f64, f64) {
    window::cell(key).map_or((0.0, 0.0, 0.0, 0.0), |c| {
        let f = super::controls::window_frame(&c.window);
        (f.origin.x, f.origin.y, f.size.width, f.size.height)
    })
}

/// Moves window `key`'s bottom left corner to (`x`, `y`) and sets its
/// content to `w` by `h` points, as a person dragging it would.
pub fn move_window(key: u64, x: f64, y: f64, w: f64, h: f64) {
    if let Some(c) = window::cell(key) {
        sys::set_content_size(&c.window, w, h);
        super::controls::set_window_origin(&c.window, objc2_foundation::NSPoint::new(x, y));
        place::report(key);
    }
}

/// The text of the restore question, when it shows.
pub fn restore_question() -> Vec<String> {
    restore::offer_text()
}

/// The text of the project layout bars on screen.
pub fn project_bar() -> Vec<String> {
    project::bar_text()
}
