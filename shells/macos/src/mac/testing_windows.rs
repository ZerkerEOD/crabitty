//! What the end-to-end test of the settings, appearance and window parts
//! (`tests/windows.rs`) reads and drives. The app never calls any of it.
//! Every function runs on the main thread (`testing::on_main`).

use super::{help, look, place, project, restore, settings, sys, tab_drag, themes, window};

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

/// What the bars the core asked for show (`Host::show_offer`: the older
/// session daemon's notice is one): their lines, and each button as its
/// title in brackets.
pub fn offer_bars() -> Vec<String> {
    window::offer_shown()
}

/// Clicks the button titled `title` of such a bar, as a person does;
/// whether there was one.
pub fn offer_click(title: &str) -> bool {
    window::offer_click(title)
}

/// What the help window shows ([`help_facts`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HelpFacts {
    /// The window is on screen.
    pub open: bool,
    /// The titles of its part buttons, in order.
    pub parts: Vec<String>,
    /// The name of the part shown.
    pub part: String,
    /// The lines of the key sheet drawn last: what, and the keys.
    pub key_lines: Vec<(String, String)>,
    /// The filter field's text.
    pub filter: String,
    /// The window's number (for a picture).
    pub number: isize,
}

/// Opens the help window as `open_help` does, at part `page` (the key
/// sheet without one).
pub fn open_help(page: Option<&str>) {
    help::open(page);
}

/// What the help window shows; `None` before it was first opened.
pub fn help_facts() -> Option<HelpFacts> {
    help::facts()
}

/// Types `text` into the help window's filter field.
pub fn help_type_filter(text: &str) {
    help::type_filter(text);
}

/// Presses Escape in the help window (made the key window first, with the
/// keyboard taken out of the filter field, where Escape is the field's
/// own), through the application as the keyboard does.
pub fn help_press_escape() {
    if let Some(w) = help::window() {
        sys::clear_first_responder(&w);
        super::testing::press_in(&w, 0x35, "\u{1b}", 0);
    }
}

/// Clicks the help window's Close button.
pub fn help_click_close() {
    help::click_close();
}

/// Shows settings page `id` (as `crabitty_core::settings::PAGES` names
/// it) as a click on its button does; `false` without such a page or
/// before the window was opened.
pub fn settings_page(id: &str) -> bool {
    settings::choose_page_named(id)
}

/// What the settings page's controls show, in order (a button as its
/// title in brackets, a label or a field as its text), and the line at
/// the bottom of the window.
pub fn settings_texts() -> (Vec<String>, String) {
    settings::shown_texts()
}

/// Clicks the `nth` button (from 0) of the settings page titled `title`;
/// `false` without one.
pub fn settings_click(title: &str, nth: usize) -> bool {
    settings::click_titled(title, nth)
}

/// The settings window's number (for a picture), 0 before it was built.
pub fn settings_number() -> isize {
    settings::window().map_or(0, |w| sys::window_number(&w))
}

/// Posts a key press (`code`, `chars`, `flags` as for
/// `testing::press`) to the settings window, as the keyboard does: it
/// reaches the window's key monitor once this call returned.
pub fn settings_post_key(code: u16, chars: &str, flags: u64) {
    if let Some(w) = settings::window() {
        super::testing::post_in(&w, code, chars, flags);
    }
}

/// The menu bar as AppKit holds it: each menu's title and its items'
/// titles ("-" for a separator).
pub fn menu_bar() -> Vec<(String, Vec<String>)> {
    super::menu::shown_bar()
}

/// What one settings row shows, read from its views
/// ([`settings_row`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SettingsRowShown {
    /// The row's key.
    pub path: String,
    /// Its title.
    pub title: String,
    /// The hint line: where the value comes from, when a change applies.
    pub hint: String,
    /// The help text.
    pub help: String,
    /// The note under the help, when there is one.
    pub note: Option<String>,
    /// What the control is ("Toggle", "Choice", "Text", "Button", "List").
    pub kind: String,
    /// What the control shows: the chosen item, the field's or label's
    /// text, "on" or "off".
    pub value: String,
    /// The control takes clicks and typing.
    pub enabled: bool,
    /// The control's tooltip (empty without one).
    pub control_tip: String,
    /// "Reset" when the row shows one: whether it can be clicked, and its
    /// tooltip.
    pub reset: Option<(bool, String)>,
}

/// The keys of every row the settings window has, on any page (none
/// before it was opened).
pub fn settings_all_paths() -> Vec<String> {
    settings::all_paths()
}

/// Types `text` into the settings window's search field.
pub fn settings_search(text: &str) {
    settings::search_for(text);
}

/// What the row of `path` shows on the page now; `None` when it is not
/// shown.
pub fn settings_row(path: &str) -> Option<SettingsRowShown> {
    settings::row_shown(path)
}

/// Chooses the item titled `label` in the pop-up menu of row `path`, as
/// a person does; `false` without such a row or item.
pub fn settings_choose(path: &str, label: &str) -> bool {
    settings::choose_in_row(path, label)
}

/// Clicks "Open Config File" at the bottom of the settings window.
pub fn settings_open_config_file() -> bool {
    settings::click_open_config_file()
}

/// The files the app asked the system to open (none is opened while a
/// test drives the app).
pub fn files_opened() -> Vec<std::path::PathBuf> {
    super::scripted::files_opened()
}

/// The cursor of window `key`'s focused pane as the renderer takes it at
/// its next capture: the shape in the render options (the configuration's
/// `cursor.shape`), the shape drawn for the pane's own view and for the
/// one view of a window of one pane without chrome (the pane's profile's
/// shape or the options' one, or the program's own once it chose one), and
/// whether the program chose one. Shapes as their names ("Block", "Bar",
/// "Underline").
pub fn cursor_drawn(key: u64) -> Option<(String, String, String, bool)> {
    use crabitty_core::render::ViewKey;
    window::with_shell(key, |s| {
        s.terminal().map(|t| {
            let r = t.renderer();
            let c = t.pane().lock().cursor();
            let drawn = |k: ViewKey| {
                if c.shape_chosen {
                    format!("{:?}", c.shape)
                } else {
                    format!("{:?}", r.view_cursor_shape(k))
                }
            };
            (
                format!("{:?}", r.options().cursor_shape),
                drawn(ViewKey(t.focused_pane().0)),
                drawn(ViewKey::PRIMARY),
                c.shape_chosen,
            )
        })
    })
    .flatten()
}

/// The menu bar after AppKit validated its items, as a person opening each
/// menu sees it: each menu's title and its items as (title, whether it can
/// be chosen, its tooltip).
pub fn menu_bar_states() -> Vec<(String, Vec<super::menu::ItemState>)> {
    super::menu::shown_bar_states()
}

/// A tab drag begins without AppKit's dragging session while `on` (a test
/// cannot post the mouse events a session tracks); the rest of the drag,
/// from the views' dragging methods on, is driven by the calls below.
pub fn script_tab_drags(on: bool) {
    tab_drag::script(on);
}

/// The tab drags begun so far: the key of the window each began in and
/// its picture's title.
pub fn tab_drags_begun() -> Vec<(u64, String)> {
    tab_drag::begun()
}

/// The token the tab drag that runs now carries.
pub fn tab_drag_token() -> Option<String> {
    tab_drag::token_now()
}

/// Physical pixels of window `key` in points of its view.
fn view_points(key: u64, x: f64, y: f64) -> (f64, f64) {
    let scale = window::cell(key).map_or(1.0, |c| {
        crate::geometry::scale(sys::backing_scale(&c.window))
    });
    (
        crate::geometry::points(x, scale),
        crate::geometry::points(y, scale),
    )
}

/// A drag carrying `token` (`ours`: from this process) is over window `key`
/// at (`x`, `y`) physical pixels, as the view's `draggingUpdated:` hands it
/// on: the operation answered (16 a move, 0 nothing).
pub fn tab_drag_over(key: u64, token: &str, ours: bool, x: f64, y: f64) -> usize {
    let (x, y) = view_points(key, x, y);
    tab_drag::over(key, ours, token, x, y)
}

/// The drag left window `key`, as the view's `draggingExited:` hands it on.
pub fn tab_drag_exit(key: u64, token: &str, ours: bool) {
    tab_drag::exited(key, ours, token);
}

/// The drag was dropped on window `key` at (`x`, `y`) physical pixels, as
/// the view's `performDragOperation:` hands it on: whether it was taken.
pub fn tab_drop(key: u64, token: &str, ours: bool, x: f64, y: f64) -> bool {
    let (x, y) = view_points(key, x, y);
    tab_drag::dropped(key, ours, token, x, y)
}

/// The dragging session ended with `operation` (16 after a drop that was
/// taken, 0 otherwise), on Escape or not, released outside every window or
/// over one of this process, as the source's
/// `draggingSession:endedAtPoint:operation:` hands it on.
pub fn tab_drag_end(operation: usize, escape: bool, outside: bool) {
    tab_drag::end_as(operation, escape, outside);
}

/// The centre of the `index`th tab of window `key`'s strip, in physical
/// pixels; `None` when the strip does not show it.
pub fn tab_point(key: u64, index: usize) -> Option<(f64, f64)> {
    window::with_shell(key, |s| {
        let t = s.terminal()?;
        let strip = t.strip_layout();
        let (_, r, _) = strip.tabs.get(index)?;
        Some((
            f64::from(r[0]) + f64::from(r[2]) / 2.0,
            f64::from(r[1]) + f64::from(r[3]) / 2.0,
        ))
    })
    .flatten()
}
