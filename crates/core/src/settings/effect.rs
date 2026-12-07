//! Why a setting has no effect now, said on its row: the facts a window
//! knows (the system, what blur this desktop can do, the Windows build,
//! the focused pane, the session daemon behind the window) laid against
//! the configuration. Pure: every shell gathers the [`Facts`] it can and
//! shows what [`note`] and [`in_force`] give, so Linux, macOS and Windows
//! say the same thing about the same case.
//!
//! One rule per case, each a function of its own below, each with a test.
//! A rule that does not know a fact says nothing: an unknown fact never
//! makes a note.

use crabitty_brand::BuildOrder;
use crabitty_config::model::{Backdrop, WindowStyle};
use crabitty_config::{Config, System};

use super::{SettingRow, ValueSource};

/// The first Windows build that shows a backdrop material (Windows 11
/// version 22H2).
pub const BACKDROP_MIN_BUILD: u32 = 22621;

/// Longest text taken from outside (a problem the daemon or the
/// notification rules report, the placement note), in characters.
const MAX_FACT_CHARS: usize = 400;

/// What a shell knows about where the settings window opened.
#[derive(Clone, Debug, PartialEq)]
pub struct Facts {
    /// The system the rows are built for.
    pub system: System,
    /// What blur behind a window this desktop can do.
    pub blur: BlurSupport,
    /// The Windows build number (`None`: not Windows, or not known).
    pub windows_build: Option<u32>,
    /// The window the settings were opened from
    /// (`TerminalWindow::settings_facts`); `None` when there is none.
    pub window: Option<WindowFacts>,
    /// The session daemon behind that window: comes from the window's
    /// session link (the build it reported in its greeting, compared with
    /// this program's, and the config problem it reports). `None` for a
    /// window that is not a session, or before the link knows.
    pub daemon: Option<DaemonFacts>,
    /// The problems found in the notification rules, channels and
    /// triggers, each a sentence: comes from the window's notification
    /// rules (its event bus). Empty when there are none or nothing is
    /// known.
    pub notify_problems: Vec<String>,
    /// What reopened windows get on this desktop, and why not more (the
    /// Linux shell's placement adapter); `None` where nothing is to be
    /// said.
    pub placement: Option<String>,
}

impl Facts {
    /// Nothing known but the system: no rule that needs a fact speaks.
    #[must_use]
    pub fn unknown(system: System) -> Self {
        Self {
            system,
            blur: BlurSupport::Unknown,
            windows_build: None,
            window: None,
            daemon: None,
            notify_problems: Vec::new(),
            placement: None,
        }
    }
}

/// Whether asking for blur behind a see-through window gives one here.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BlurSupport {
    /// Not known (no rule speaks).
    #[default]
    Unknown,
    /// It does.
    Available,
    /// The desktop's compositor offers no blur behind windows.
    CompositorLacks,
    /// The toolkit is too old to pass the request on.
    ToolkitTooOld,
    /// The window is drawn in software.
    SoftwareRendering,
}

/// What the window the settings were opened from knows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WindowFacts {
    /// The window is a session of a session daemon.
    pub session: bool,
    /// The program in the focused pane chose its own cursor (shape and
    /// blinking) and has not given the choice back.
    pub cursor_chosen_by_program: bool,
    /// The window is shown as glass.
    pub glass_shown: bool,
    /// A backdrop material shows through the tab bar (Windows).
    pub backdrop_shown: bool,
}

/// What the session daemon behind the window reported.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DaemonFacts {
    /// Its build against this program's (`compare_builds(VERSION_TEXT,
    /// its greeting's app_version)`).
    pub order: BuildOrder,
    /// Why it could not take the config file, as it says it.
    pub config_problem: Option<String>,
}

// ------------------------------------------------------------ sentences

/// Blur under glass.
pub const BLUR_UNDER_GLASS: &str = "\"Window style\" is Glass, which always blurs what is behind the window, so this switch has no effect.";
/// Blur on an opaque window.
pub const BLUR_OPAQUE: &str = "The background is opaque, so there is nothing behind the window to blur. Lower \"Background opacity\" to see the blur.";
/// Blur where the compositor has none.
pub const BLUR_NO_COMPOSITOR: &str =
    "Your desktop does not offer blur behind windows, so this setting has no effect here.";
/// Blur with a toolkit too old for it.
pub const BLUR_OLD_TOOLKIT: &str = "The GTK version on this computer cannot ask the desktop for blur behind windows, so this setting has no effect here.";
/// Blur when drawing in software.
pub const BLUR_SOFTWARE: &str =
    "The window is drawn without the graphics card here, so blur behind it is not available.";
/// Blur on Windows with a chosen material.
pub const BLUR_WINDOWS_MATERIAL: &str = "On Windows, blur is used only with the Automatic backdrop material, which then becomes Acrylic. With the material now chosen under \"Backdrop material\", this switch has no effect.";
/// Blur on a Windows build without materials.
pub const BLUR_OLD_WINDOWS: &str = "Blur behind the window needs Windows 11 version 22H2 or later, so this setting has no effect on this version of Windows.";
/// A backdrop material behind an opaque background.
pub const BACKDROP_OPAQUE: &str = "The background is opaque, so the material shows only behind the tab bar. Lower \"Background opacity\" to see it behind the text.";
/// A backdrop on a Windows build without materials.
pub const BACKDROP_OLD_WINDOWS: &str = "Backdrop materials need Windows 11 version 22H2 or later, so this version of Windows shows none.";
/// Opacity 1 under glass.
pub const OPACITY_UNDER_GLASS: &str =
    "Glass windows are never fully opaque: at 1 the background is shown at 0.72.";
/// The active tab's colour under glass.
pub const TAB_UNDER_GLASS: &str = "Glass windows draw the selected tab as tinted glass, so this colour has no effect while \"Window style\" is Glass.";
/// The tab bar's colour behind a material.
pub const TAB_BAR_UNDER_MATERIAL: &str = "The backdrop material shows through the tab bar, so this colour does not show. Choose None under \"Backdrop material\" to see it.";
/// The cursor shape a program chose.
pub const CURSOR_SHAPE_CHOSEN: &str = "The program in the focused pane chose its own cursor shape, which it keeps until it gives the choice back.";
/// The blinking of a cursor a program chose.
pub const CURSOR_BLINK_CHOSEN: &str = "The program in the focused pane chose its own cursor: it blinks only when that program asks for blinking and this setting is on.";
/// The kept text of plain windows while new windows are sessions.
pub const KEPT_TEXT_SESSIONS: &str = "New windows are sessions while \"Keep new windows running\" is on, and a session keeps its text with \"Save scrollback to disk\" instead. This setting applies only to windows that are not sessions.";
/// A daemon of an older build.
pub const DAEMON_OLDER: &str = "The session daemon is from an older build than this window and may not apply this setting to your sessions until it is updated.";
/// A value from the command line.
pub const FROM_COMMAND_LINE: &str = "This value is set on the command line, which wins over Settings, so it cannot be changed here.";
/// A value from local.toml.
pub const FROM_LOCAL_FILE: &str = "This value is set in local.toml, the settings of this device only, which win over your config file. Change it there.";

/// One rule: the sentence it says of a row, if it says one.
type Rule = fn(&SettingRow, &Config, &Facts) -> Option<String>;

/// The note of `row`: every sentence of the rules that apply, in the
/// order of the rules, or `None`.
pub fn note(row: &SettingRow, config: &Config, facts: &Facts) -> Option<String> {
    let rules: [Rule; 12] = [
        command_line,
        local_file,
        blur,
        backdrop,
        opacity,
        tab_active_background,
        tab_bar_background,
        cursor,
        kept_text,
        daemon,
        notify_problems,
        placement,
    ];
    let said: Vec<String> = rules
        .iter()
        .filter_map(|rule| rule(row, config, facts))
        .collect();
    (!said.is_empty()).then(|| said.join(" "))
}

/// The value in force, as the row's control would show it, where it
/// differs from the stored one: the background of a glass window whose
/// opacity is 1.
pub fn in_force(row: &SettingRow, config: &Config, facts: &Facts) -> Option<String> {
    (row.path == "window.opacity" && glass(config, facts) && config.window.opacity >= 1.0)
        .then(|| format!("{}", crate::apply::GLASS_OPACITY))
}

/// Whether the window is glass: as shown, when the window is known; as
/// the configuration asks otherwise.
fn glass(config: &Config, facts: &Facts) -> bool {
    facts
        .window
        .map_or(config.window.style == WindowStyle::Glass, |w| w.glass_shown)
}

/// `text` without control characters and cut to [`MAX_FACT_CHARS`]: it
/// comes from another process or from the person's own files.
fn clean(text: &str) -> String {
    let t: String = text
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_FACT_CHARS)
        .collect();
    t.trim().to_owned()
}

// ------------------------------------------------------------ rules

/// A value the command line sets: Settings cannot change it.
fn command_line(row: &SettingRow, _: &Config, _: &Facts) -> Option<String> {
    (row.source == ValueSource::CommandLine && row.editable && row.read_only_reason().is_none())
        .then(|| FROM_COMMAND_LINE.to_owned())
}

/// A value local.toml sets: it wins over the file Settings writes.
fn local_file(row: &SettingRow, _: &Config, _: &Facts) -> Option<String> {
    (row.in_local_file && row.source != ValueSource::CommandLine && row.editable)
        .then(|| FROM_LOCAL_FILE.to_owned())
}

/// Blur: under glass, on an opaque window, where the desktop cannot, and
/// on Windows with another material than Automatic. The first that holds.
fn blur(row: &SettingRow, config: &Config, facts: &Facts) -> Option<String> {
    if row.path != "window.blur" {
        return None;
    }
    if glass(config, facts) {
        return Some(BLUR_UNDER_GLASS.to_owned());
    }
    if config.window.opacity >= 1.0 {
        return Some(BLUR_OPAQUE.to_owned());
    }
    // Windows blurs with a material, which older builds do not have.
    if facts.system == System::Windows
        && facts.windows_build.is_some_and(|b| b < BACKDROP_MIN_BUILD)
    {
        return Some(BLUR_OLD_WINDOWS.to_owned());
    }
    let unsupported = match facts.blur {
        BlurSupport::CompositorLacks => Some(BLUR_NO_COMPOSITOR),
        BlurSupport::ToolkitTooOld => Some(BLUR_OLD_TOOLKIT),
        BlurSupport::SoftwareRendering => Some(BLUR_SOFTWARE),
        BlurSupport::Unknown | BlurSupport::Available => None,
    };
    if let Some(s) = unsupported {
        return Some(s.to_owned());
    }
    (facts.system == System::Windows && config.window.backdrop != Backdrop::Auto)
        .then(|| BLUR_WINDOWS_MATERIAL.to_owned())
}

/// A backdrop material on a Windows build that has none, or behind an
/// opaque background, where it shows only through the tab bar.
fn backdrop(row: &SettingRow, config: &Config, facts: &Facts) -> Option<String> {
    if row.path != "window.backdrop" || facts.system != System::Windows {
        return None;
    }
    if facts.windows_build.is_some_and(|b| b < BACKDROP_MIN_BUILD) {
        return Some(BACKDROP_OLD_WINDOWS.to_owned());
    }
    (config.window.backdrop != Backdrop::None
        && config.window.opacity >= 1.0
        && !glass(config, facts))
    .then(|| BACKDROP_OPAQUE.to_owned())
}

/// Opacity 1 under glass ([`in_force`] gives the value shown).
fn opacity(row: &SettingRow, config: &Config, facts: &Facts) -> Option<String> {
    (row.path == "window.opacity" && glass(config, facts) && config.window.opacity >= 1.0)
        .then(|| OPACITY_UNDER_GLASS.to_owned())
}

/// The selected tab's background under glass.
fn tab_active_background(row: &SettingRow, config: &Config, facts: &Facts) -> Option<String> {
    (row.path == "colors.tab_active_background" && glass(config, facts))
        .then(|| TAB_UNDER_GLASS.to_owned())
}

/// The tab bar's background behind a backdrop material.
fn tab_bar_background(row: &SettingRow, _: &Config, facts: &Facts) -> Option<String> {
    (row.path == "colors.tab_bar_background" && facts.window.is_some_and(|w| w.backdrop_shown))
        .then(|| TAB_BAR_UNDER_MATERIAL.to_owned())
}

/// The cursor a program in the focused pane chose.
fn cursor(row: &SettingRow, _: &Config, facts: &Facts) -> Option<String> {
    if !facts.window.is_some_and(|w| w.cursor_chosen_by_program) {
        return None;
    }
    match row.path {
        "cursor.shape" => Some(CURSOR_SHAPE_CHOSEN.to_owned()),
        "cursor.blink" => Some(CURSOR_BLINK_CHOSEN.to_owned()),
        _ => None,
    }
}

/// The kept text of plain windows while every new window is a session.
fn kept_text(row: &SettingRow, config: &Config, _: &Facts) -> Option<String> {
    (row.path == "restore.persist_scrollback" && config.sessiond.default_persistent)
        .then(|| KEPT_TEXT_SESSIONS.to_owned())
}

/// A setting the session daemon reads, while the daemon behind the window
/// could not take the config file or is from an older build.
fn daemon(row: &SettingRow, _: &Config, facts: &Facts) -> Option<String> {
    let d = facts.daemon.as_ref()?;
    row.reader.daemon_scope()?;
    let mut said = Vec::new();
    if let Some(p) = d.config_problem.as_deref().map(clean)
        && !p.is_empty()
    {
        said.push(p);
    }
    if d.order == BuildOrder::TheirsOlder {
        said.push(DAEMON_OLDER.to_owned());
    }
    (!said.is_empty()).then(|| said.join(" "))
}

/// The problems of the notification rules, on the rows of the rules, the
/// channels and the triggers: the first two, and how many more.
fn notify_problems(row: &SettingRow, _: &Config, facts: &Facts) -> Option<String> {
    if !matches!(
        row.path,
        "notify.rule" | "notify.channel" | "notify.trigger"
    ) {
        return None;
    }
    let problems: Vec<String> = facts
        .notify_problems
        .iter()
        .map(|p| clean(p).trim_end_matches('.').to_owned())
        .filter(|p| !p.is_empty())
        .collect();
    let n = problems.len();
    let shown = problems
        .iter()
        .take(2)
        .cloned()
        .collect::<Vec<_>>()
        .join("; ");
    match n {
        0 => None,
        1 => Some(format!("1 problem in your notification rules: {shown}.")),
        2 => Some(format!("2 problems in your notification rules: {shown}.")),
        _ => Some(format!(
            "{n} problems in your notification rules: {shown}; and {} more.",
            n - 2
        )),
    }
}

/// What this desktop does with a reopened window's place.
fn placement(row: &SettingRow, _: &Config, facts: &Facts) -> Option<String> {
    if row.path != "restore.placement" {
        return None;
    }
    let p = clean(facts.placement.as_deref()?);
    (!p.is_empty()).then_some(p)
}

#[cfg(test)]
mod tests {
    use super::super::SettingsModel;
    use super::*;
    use crabitty_config::edit::Value;

    /// The row of `path` built for `system` from `config`.
    fn row_for(config: &Config, path: &str, system: System) -> SettingRow {
        SettingsModel::build_for(config, &Default::default(), system)
            .row(path)
            .unwrap_or_else(|| panic!("{path} on {system:?}"))
            .clone()
    }

    fn row(config: &Config, path: &str) -> SettingRow {
        row_for(config, path, System::Linux)
    }

    fn window(f: impl FnOnce(&mut WindowFacts)) -> Option<WindowFacts> {
        let mut w = WindowFacts::default();
        f(&mut w);
        Some(w)
    }

    fn see_through() -> Config {
        let mut c = Config::default();
        c.window.opacity = 0.8;
        c
    }

    fn glassy() -> Config {
        let mut c = Config::default();
        c.window.style = WindowStyle::Glass;
        c
    }

    /// Broken, this shows the blur switch looking as if it works under
    /// glass, which always blurs.
    #[test]
    fn blur_under_glass() {
        let c = glassy();
        let f = Facts::unknown(System::Linux);
        assert_eq!(
            note(&row(&c, "window.blur"), &c, &f).as_deref(),
            Some(BLUR_UNDER_GLASS)
        );
        // The window as shown wins over the file: a shell that cannot show
        // glass shows a solid window.
        let mut solid = f.clone();
        solid.window = window(|_| {});
        let c2 = {
            let mut c = see_through();
            c.window.style = WindowStyle::Glass;
            c
        };
        assert_eq!(note(&row(&c2, "window.blur"), &c2, &solid), None);
    }

    /// Broken, this shows blur at opacity 1 without a word that there is
    /// nothing to blur.
    #[test]
    fn blur_on_an_opaque_window() {
        let c = Config::default();
        let f = Facts::unknown(System::Linux);
        assert_eq!(
            note(&row(&c, "window.blur"), &c, &f).as_deref(),
            Some(BLUR_OPAQUE)
        );
        let c = see_through();
        assert_eq!(note(&row(&c, "window.blur"), &c, &f), None);
    }

    /// Broken, this shows a desktop that cannot blur not said, or said
    /// with the wrong reason, or a reason given while nothing is known.
    #[test]
    fn blur_support_cases() {
        let c = see_through();
        for (support, want) in [
            (BlurSupport::Unknown, None),
            (BlurSupport::Available, None),
            (BlurSupport::CompositorLacks, Some(BLUR_NO_COMPOSITOR)),
            (BlurSupport::ToolkitTooOld, Some(BLUR_OLD_TOOLKIT)),
            (BlurSupport::SoftwareRendering, Some(BLUR_SOFTWARE)),
        ] {
            let mut f = Facts::unknown(System::Linux);
            f.blur = support;
            assert_eq!(
                note(&row(&c, "window.blur"), &c, &f).as_deref(),
                want,
                "{support:?}"
            );
        }
    }

    /// Broken, this shows blur on Windows looking as if it works with a
    /// material other than Automatic, which decides alone there.
    #[test]
    fn blur_on_windows_needs_the_automatic_material() {
        let mut c = see_through();
        let f = Facts::unknown(System::Windows);
        let r = row_for(&c, "window.blur", System::Windows);
        assert_eq!(note(&r, &c, &f), None);
        c.window.backdrop = Backdrop::Mica;
        assert_eq!(note(&r, &c, &f).as_deref(), Some(BLUR_WINDOWS_MATERIAL));
        // Not said on the other systems, which have no materials.
        let f = Facts::unknown(System::Macos);
        let r = row_for(&c, "window.blur", System::Macos);
        assert_eq!(note(&r, &c, &f), None);
    }

    /// Broken, this shows a backdrop offered on a Windows build that shows
    /// none, without a word, or the word on a build that has them.
    #[test]
    fn backdrop_on_an_old_windows_build() {
        let c = see_through();
        let r = row_for(&c, "window.backdrop", System::Windows);
        let mut f = Facts::unknown(System::Windows);
        assert_eq!(note(&r, &c, &f), None, "unknown build");
        f.windows_build = Some(19045);
        assert_eq!(note(&r, &c, &f).as_deref(), Some(BACKDROP_OLD_WINDOWS));
        f.windows_build = Some(BACKDROP_MIN_BUILD);
        assert_eq!(note(&r, &c, &f), None);
    }

    /// Broken, this shows the backdrop row silent while the material is
    /// hidden behind an opaque background (the person changes it and sees
    /// nothing but the tab bar change), or speaking where the material
    /// does show: a see-through or glass window, or no material chosen.
    #[test]
    fn backdrop_behind_an_opaque_background() {
        let mut c = Config::default();
        let f = Facts::unknown(System::Windows);
        let r = |c: &Config| row_for(c, "window.backdrop", System::Windows);
        assert_eq!(note(&r(&c), &c, &f).as_deref(), Some(BACKDROP_OPAQUE));
        c.window.backdrop = Backdrop::None;
        assert_eq!(note(&r(&c), &c, &f), None, "no material chosen");
        let c = see_through();
        assert_eq!(note(&r(&c), &c, &f), None, "a see-through background");
        let c = glassy();
        assert_eq!(note(&r(&c), &c, &f), None, "glass");
        // An old build says that instead: there is no material at all.
        let c = Config::default();
        let mut old = f.clone();
        old.windows_build = Some(19045);
        assert_eq!(
            note(&r(&c), &c, &old).as_deref(),
            Some(BACKDROP_OLD_WINDOWS)
        );
    }

    /// Broken, this shows the blur switch on a Windows build without
    /// materials blaming "your desktop", or silent, or the Windows
    /// sentence on a build that has them or on another system.
    #[test]
    fn blur_on_an_old_windows_build() {
        let c = see_through();
        let r = row_for(&c, "window.blur", System::Windows);
        let mut f = Facts::unknown(System::Windows);
        f.windows_build = Some(19045);
        f.blur = BlurSupport::CompositorLacks;
        assert_eq!(note(&r, &c, &f).as_deref(), Some(BLUR_OLD_WINDOWS));
        f.windows_build = Some(BACKDROP_MIN_BUILD);
        f.blur = BlurSupport::Available;
        assert_eq!(note(&r, &c, &f), None);
        let mut linux = Facts::unknown(System::Linux);
        linux.windows_build = Some(19045);
        let r = row(&c, "window.blur");
        assert_eq!(note(&r, &c, &linux), None);
    }

    /// Broken, this shows a note naming another row by a name that row
    /// does not have (a title changed and the note still says the old
    /// one), so the person looks for a setting that is not there.
    #[test]
    fn a_row_named_in_a_note_has_that_title() {
        let c = Config::default();
        let titles: std::collections::BTreeSet<String> = System::ALL
            .into_iter()
            .flat_map(|s| SettingsModel::build_for(&c, &Default::default(), s).rows)
            .map(|r| r.title)
            .collect();
        let mut named = 0;
        for s in [
            BLUR_UNDER_GLASS,
            BLUR_OPAQUE,
            BLUR_WINDOWS_MATERIAL,
            BACKDROP_OPAQUE,
            TAB_UNDER_GLASS,
            TAB_BAR_UNDER_MATERIAL,
            KEPT_TEXT_SESSIONS,
        ] {
            let parts: Vec<&str> = s.split('"').collect();
            assert!(parts.len() % 2 == 1, "an open quote in {s}");
            for name in parts.iter().skip(1).step_by(2) {
                assert!(titles.contains(*name), "no row is called {name:?}: {s}");
                named += 1;
            }
        }
        assert!(named >= 8, "{named}");
    }

    /// Broken, this shows the opacity row saying 1 while a glass window is
    /// see-through at 0.72, or saying so for a glass window set below 1.
    #[test]
    fn opacity_one_under_glass() {
        let c = glassy();
        let f = Facts::unknown(System::Linux);
        let r = row(&c, "window.opacity");
        assert_eq!(note(&r, &c, &f).as_deref(), Some(OPACITY_UNDER_GLASS));
        assert_eq!(in_force(&r, &c, &f).as_deref(), Some("0.72"));
        let mut c = glassy();
        c.window.opacity = 0.6;
        let r = row(&c, "window.opacity");
        assert_eq!(note(&r, &c, &f), None);
        assert_eq!(in_force(&r, &c, &f), None);
        let c = Config::default();
        assert_eq!(in_force(&row(&c, "window.opacity"), &c, &f), None);
    }

    /// Broken, this shows the active tab colour looking as if it works on a
    /// glass window, which draws the tab as glass.
    #[test]
    fn active_tab_colour_under_glass() {
        let f = Facts::unknown(System::Linux);
        let c = glassy();
        let r = row(&c, "colors.tab_active_background");
        assert_eq!(note(&r, &c, &f).as_deref(), Some(TAB_UNDER_GLASS));
        let c = Config::default();
        assert_eq!(note(&row(&c, "colors.tab_active_background"), &c, &f), None);
    }

    /// Broken, this shows the tab bar colour looking as if it works where a
    /// backdrop material shows through the bar.
    #[test]
    fn tab_bar_colour_behind_a_material() {
        let c = Config::default();
        let r = row_for(&c, "colors.tab_bar_background", System::Windows);
        let mut f = Facts::unknown(System::Windows);
        assert_eq!(note(&r, &c, &f), None);
        f.window = window(|w| w.backdrop_shown = true);
        assert_eq!(note(&r, &c, &f).as_deref(), Some(TAB_BAR_UNDER_MATERIAL));
    }

    /// Broken, this shows the cursor rows looking as if they work while the
    /// program in the focused pane chose its own cursor, which keeps it.
    #[test]
    fn the_cursor_a_program_chose() {
        let c = Config::default();
        let mut f = Facts::unknown(System::Linux);
        f.window = window(|_| {});
        assert_eq!(note(&row(&c, "cursor.shape"), &c, &f), None);
        f.window = window(|w| w.cursor_chosen_by_program = true);
        assert_eq!(
            note(&row(&c, "cursor.shape"), &c, &f).as_deref(),
            Some(CURSOR_SHAPE_CHOSEN)
        );
        assert_eq!(
            note(&row(&c, "cursor.blink"), &c, &f).as_deref(),
            Some(CURSOR_BLINK_CHOSEN)
        );
        assert_eq!(note(&row(&c, "cursor.blink_interval_ms"), &c, &f), None);
    }

    /// Broken, this shows "Restore window text" looking as if it acts while
    /// every new window is a session, which keeps its text otherwise.
    #[test]
    fn kept_text_while_new_windows_are_sessions() {
        let f = Facts::unknown(System::Linux);
        let mut c = Config::default();
        c.sessiond.default_persistent = true;
        let r = row(&c, "restore.persist_scrollback");
        assert_eq!(note(&r, &c, &f).as_deref(), Some(KEPT_TEXT_SESSIONS));
        c.sessiond.default_persistent = false;
        assert_eq!(note(&r, &c, &f), None);
    }

    /// Broken, this shows a setting of the daemon looking as if it acts
    /// while the daemon could not read the config file or is an older
    /// build, or a window setting blamed on the daemon.
    #[test]
    fn the_daemon_behind_the_window() {
        let c = Config::default();
        let mut f = Facts::unknown(System::Linux);
        let daemon_row = row(&c, "sessiond.exit_when_idle");
        let window_row = row(&c, "font.size");
        f.daemon = Some(DaemonFacts {
            order: BuildOrder::Same,
            config_problem: None,
        });
        assert_eq!(note(&daemon_row, &c, &f), None);
        f.daemon = Some(DaemonFacts {
            order: BuildOrder::TheirsOlder,
            config_problem: None,
        });
        assert_eq!(note(&daemon_row, &c, &f).as_deref(), Some(DAEMON_OLDER));
        assert_eq!(note(&window_row, &c, &f), None);
        let problem =
            "The session daemon could not read your config file; it keeps the settings it had.";
        f.daemon = Some(DaemonFacts {
            order: BuildOrder::Same,
            config_problem: Some(format!("{problem}\u{1b}[31m")),
        });
        assert_eq!(
            note(&daemon_row, &c, &f).as_deref(),
            Some(format!("{problem}[31m").as_str())
        );
        // A setting both read: the shell's daemon part counts.
        assert!(note(&row(&c, "shell.program"), &c, &f).is_some());
    }

    /// Broken, this shows a notification channel that sends nothing (such
    /// as one of the removed kind `email`) not said where a person looks,
    /// or the count and the "more" wrong.
    #[test]
    fn notification_problems_on_their_rows() {
        let c = Config::default();
        let mut f = Facts::unknown(System::Linux);
        let r = row(&c, "notify.channel");
        assert_eq!(note(&r, &c, &f), None);
        f.notify_problems = vec!["Channel \"mail\" is of a kind that is no longer offered.".into()];
        assert_eq!(
            note(&r, &c, &f).as_deref(),
            Some(
                "1 problem in your notification rules: Channel \"mail\" is of a kind that is no longer offered."
            )
        );
        f.notify_problems = vec!["A.".into(), "B.".into()];
        assert_eq!(
            note(&row(&c, "notify.rule"), &c, &f).as_deref(),
            Some("2 problems in your notification rules: A; B.")
        );
        f.notify_problems = vec!["A.".into(), "B.".into(), "C.".into(), "D.".into()];
        assert_eq!(
            note(&row(&c, "notify.trigger"), &c, &f).as_deref(),
            Some("4 problems in your notification rules: A; B; and 2 more.")
        );
        assert_eq!(note(&row(&c, "notify.log_text"), &c, &f), None);
    }

    /// Broken, this shows the placement note of the Linux shell missing
    /// from the shared row, or shown on another row.
    #[test]
    fn placement_through_the_facts() {
        let c = Config::default();
        let mut f = Facts::unknown(System::Linux);
        assert_eq!(note(&row(&c, "restore.placement"), &c, &f), None);
        f.placement = Some("This desktop puts windows where it likes.".into());
        assert_eq!(
            note(&row(&c, "restore.placement"), &c, &f).as_deref(),
            Some("This desktop puts windows where it likes.")
        );
        assert_eq!(note(&row(&c, "restore.max_windows"), &c, &f), None);
    }

    /// Broken, this shows a value from the command line or from local.toml
    /// looking as if Settings could change it.
    #[test]
    fn values_settings_cannot_change() {
        let c = Config::default();
        let f = Facts::unknown(System::Linux);
        let mut r = row(&c, "font.size");
        assert_eq!(note(&r, &c, &f), None);
        r.source = ValueSource::CommandLine;
        assert_eq!(note(&r, &c, &f).as_deref(), Some(FROM_COMMAND_LINE));
        r.source = ValueSource::User;
        r.in_local_file = true;
        assert_eq!(note(&r, &c, &f).as_deref(), Some(FROM_LOCAL_FILE));
    }

    /// Broken, this shows a sentence a person reads that is not a plain
    /// sentence: no capital, no full stop, a dash or an internal word.
    #[test]
    fn the_sentences_read_plainly() {
        for s in [
            BLUR_UNDER_GLASS,
            BLUR_OPAQUE,
            BLUR_NO_COMPOSITOR,
            BLUR_OLD_TOOLKIT,
            BLUR_SOFTWARE,
            BLUR_WINDOWS_MATERIAL,
            BLUR_OLD_WINDOWS,
            BACKDROP_OPAQUE,
            BACKDROP_OLD_WINDOWS,
            OPACITY_UNDER_GLASS,
            TAB_UNDER_GLASS,
            TAB_BAR_UNDER_MATERIAL,
            CURSOR_SHAPE_CHOSEN,
            CURSOR_BLINK_CHOSEN,
            KEPT_TEXT_SESSIONS,
            DAEMON_OLDER,
            FROM_COMMAND_LINE,
            FROM_LOCAL_FILE,
        ] {
            // A sentence may start with the name of a row, in quotes.
            assert!(
                s.trim_start_matches('"')
                    .starts_with(|c: char| c.is_uppercase()),
                "{s}"
            );
            assert!(s.ends_with('.'), "{s}");
            for bad in [
                " - ", "\u{2014}", "sessiond", "wired", "scope", "reader", "!",
            ] {
                assert!(!s.contains(bad), "{bad:?} in {s}");
            }
        }
        // A value a test needs: the glass opacity as the row shows it.
        assert_eq!(format!("{}", crate::apply::GLASS_OPACITY), "0.72");
        assert!(matches!(
            row(&glassy(), "window.opacity").current,
            Some(Value::Float(_))
        ));
    }
}
