//! What a plugin's calls about windows (plugin API 1.2) can get on
//! Windows, decided without Win32; `win::plugin_windows` reads and sets the
//! windows.
//!
//! - Windows lets an application give a window its size, its monitor, its
//!   position and its state (normal, maximised, full screen), before and
//!   after it is on screen.
//! - It does not let an application put a window on a virtual desktop it
//!   chooses, nor snap a window into a layout: there is no public call for
//!   either. A workspace is never set and every window floats. A call that
//!   asks only for those is answered "not supported" with the reason; a
//!   call that asks for more gets the rest, and its answer leaves those
//!   parts out.
//! - Maximising and full screen take a moment: an answer is given when the
//!   window shows what was asked, or after [`DEADLINE`] with what it shows
//!   then. A part is named in an answer only when the window is seen to
//!   have it.
//! - A position is the top left corner of the window's frame in physical
//!   pixels of the virtual screen (the process is Per-Monitor v2 aware),
//!   counted from the top left corner of the primary monitor. A position is
//!   clamped into the work area of its monitor.
//! - A size is in cells: the client area grows or shrinks by whole cells
//!   from what it is now, never past the monitor's work area.
//! - A monitor is named after its device (`DISPLAY1` for `\\.\DISPLAY1`).

use std::time::Duration;

use crabitty_core::plugins::windows::{
    Parts, PlaceSupport, WindowAnswer, WindowError, WindowShown, WindowWant,
};
use crabitty_ipc::{LayoutOutcome, LayoutReport};

/// A rectangle `x, y, width, height` in physical pixels of the virtual
/// screen (top left origin, `y` down).
pub(crate) type Frame = [i32; 4];

/// The first look at a window after a call changed it.
pub(crate) const SETTLE: Duration = Duration::from_millis(400);
/// The looks after that.
pub(crate) const TICK: Duration = Duration::from_millis(200);
/// The answer is given by then at the latest (the plugin host waits five
/// seconds for the whole call).
pub(crate) const DEADLINE: Duration = Duration::from_secs(3);

/// The desktop's name for a plugin.
pub(crate) const DESKTOP: &str = "Windows";
/// What a plugin is told is missing here.
pub(crate) const NOTE: &str = "On Windows an application cannot put a window on a virtual \
                               desktop or snap it into a layout, so a window is never put on a \
                               workspace and never tiled.";
/// Why a workspace is not set.
pub(crate) const NO_WORKSPACE: &str =
    "Windows does not let an application put a window on a virtual desktop";
/// Why a window is not tiled.
pub(crate) const NO_TILING: &str =
    "Windows does not let an application snap a window into a layout";
/// Why the windows of an earlier run are not brought back.
pub(crate) const NO_RESTORE: &str =
    "windows are not recorded on Windows yet, so none can be brought back";
/// A window a plugin asked for did not open (the shell's own sentence can
/// name a profile, a folder or a session: a plugin hears only this).
pub(crate) const NOT_OPENED: &str = "the window could not be opened";
/// The open windows could not be written as a layout (why is the user's
/// to read, not a plugin's).
pub(crate) const NOT_SAVED: &str = "the open windows cannot be saved as a layout";

/// The parts a window can get here, before and after it is on screen.
const SETTABLE: u8 =
    Parts::STATE | Parts::SIZE | Parts::MONITOR | Parts::FLOATING | Parts::POSITION;

/// What a plugin can do with windows here.
pub(crate) fn support() -> PlaceSupport {
    PlaceSupport {
        desktop: DESKTOP.to_owned(),
        read: Parts(Parts::STATE | Parts::SIZE | Parts::MONITOR),
        before_show: Parts(SETTABLE),
        after_show: Parts(SETTABLE),
        note: NOTE.to_owned(),
    }
}

/// The parts of `want` that Windows can never do, with the reason of each.
fn impossible(want: &WindowWant) -> Vec<&'static str> {
    let mut why = Vec::new();
    if want.workspace.is_some() {
        why.push(NO_WORKSPACE);
    }
    if want.floating == Some(false) {
        why.push(NO_TILING);
    }
    why
}

/// Whether a placement of a window on screen is refused as a whole: it
/// asks for something, and only for what Windows cannot do. The answer
/// then says why ("not supported"), so that nothing is dropped silently.
pub(crate) fn refused(want: &WindowWant) -> Option<WindowError> {
    let why = impossible(want);
    if why.is_empty() {
        return None;
    }
    let mut rest = want.clone();
    rest.workspace = None;
    if rest.floating == Some(false) {
        rest.floating = None;
    }
    // A position goes with floating; asked with "tiled" it is not used.
    if want.floating == Some(false) {
        rest.position = None;
    }
    (rest.asked() == Parts(0)).then(|| WindowError::Unsupported(why.join("; ")))
}

/// How a window shows, from its full screen state and whether it is
/// maximised.
pub(crate) const fn shown(full: bool, zoomed: bool) -> WindowShown {
    if full {
        WindowShown::Fullscreen
    } else if zoomed {
        WindowShown::Maximized
    } else {
        WindowShown::Normal
    }
}

/// What is done for a window a plugin opens: a window that shows a session
/// the plugin named gets its state and size only, and is left where
/// Windows puts it (as on Linux and macOS).
pub(crate) fn for_new_window(want: &WindowWant, named_session: bool) -> WindowWant {
    if named_session {
        WindowWant {
            state: want.state,
            size: want.size,
            ..WindowWant::default()
        }
    } else {
        want.clone()
    }
}

/// The position to set: none for a window asked not to float.
pub(crate) fn position_of(want: &WindowWant) -> Option<(i32, i32)> {
    want.position.filter(|_| want.floating != Some(false))
}

/// What a window shows a moment after a call.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Seen {
    /// Normal, maximised or full screen.
    pub state: WindowShown,
    /// Columns and rows as plugins see them.
    pub cells: Option<(u32, u32)>,
    /// The name of the monitor it is on.
    pub screen: Option<String>,
    /// The top left corner of its frame.
    pub corner: Option<(i32, i32)>,
}

/// The parts of `want` the window has, as `seen`. A workspace never, and
/// "floating" only when floating was asked for (every window floats).
pub(crate) fn placed(want: &WindowWant, seen: &Seen) -> Parts {
    let size = want.size.map(|(c, r)| (u32::from(c), u32::from(r)));
    let position = position_of(want);
    Parts(0)
        .with(Parts::STATE, want.state.is_some_and(|s| s == seen.state))
        .with(Parts::SIZE, size.is_some() && size == seen.cells)
        .with(
            Parts::MONITOR,
            want.monitor.is_some() && want.monitor == seen.screen,
        )
        .with(
            Parts::POSITION,
            position.is_some() && position == seen.corner,
        )
        .with(Parts::FLOATING, want.floating == Some(true))
}

/// Whether the answer is due after `waited`: from [`SETTLE`] on once the
/// state and the size asked for show (the monitor and the position are set
/// at once), and at [`DEADLINE`] in any case.
pub(crate) fn settled(want: &WindowWant, seen: &Seen, waited: Duration) -> bool {
    if waited >= DEADLINE {
        return true;
    }
    if waited < SETTLE {
        return false;
    }
    let got = placed(want, seen);
    let state = want.state.is_none() || got.has(Parts::STATE);
    let size = want.size.is_none() || got.has(Parts::SIZE);
    state && size
}

/// The name a monitor is known by: its device name without the `\\.\`
/// prefix (`DISPLAY1`), kept to the letters a record's monitor name may
/// hold; `display-<n>` (counted from 1) when that leaves nothing.
pub(crate) fn monitor_name(device: &str, index: usize) -> String {
    let bare = device.strip_prefix("\\\\.\\").unwrap_or(device);
    let clean: String = bare
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '+' | '-'))
        .take(64)
        .collect();
    if clean.is_empty() {
        format!("display-{}", index + 1)
    } else {
        clean
    }
}

/// How much of `a` lies on `b` (area in square pixels, 0 when apart).
fn overlap(a: Frame, b: Frame) -> i64 {
    let w = (i64::from(a[0]) + i64::from(a[2])).min(i64::from(b[0]) + i64::from(b[2]))
        - i64::from(a[0].max(b[0]));
    let h = (i64::from(a[1]) + i64::from(a[3])).min(i64::from(b[1]) + i64::from(b[3]))
        - i64::from(a[1].max(b[1]));
    if w > 0 && h > 0 { w * h } else { 0 }
}

/// How far the point `p` is from `r` (squared, 0 inside it).
fn distance(p: (i32, i32), r: Frame) -> i64 {
    let (px, py) = (i64::from(p.0), i64::from(p.1));
    let (x0, y0) = (i64::from(r[0]), i64::from(r[1]));
    let (x1, y1) = (x0 + i64::from(r[2]), y0 + i64::from(r[3]));
    let dx = (x0 - px).max(px - x1).max(0);
    let dy = (y0 - py).max(py - y1).max(0);
    dx * dx + dy * dy
}

/// The monitor a window of `size` with its corner at `at` goes on: the
/// monitor named (its index in `screens`), else the one it overlaps most,
/// else the one nearest the corner. `None` without monitors.
pub(crate) fn screen_for(
    at: (i32, i32),
    size: (i32, i32),
    screens: &[Frame],
    named: Option<usize>,
) -> Option<usize> {
    if let Some(i) = named.filter(|i| *i < screens.len()) {
        return Some(i);
    }
    let window = [at.0, at.1, size.0, size.1];
    let most = screens
        .iter()
        .enumerate()
        .map(|(i, s)| (i, overlap(window, *s)))
        .filter(|(_, a)| *a > 0)
        .max_by_key(|(_, a)| *a)
        .map(|(i, _)| i);
    most.or_else(|| {
        screens
            .iter()
            .enumerate()
            .min_by_key(|(_, s)| distance(at, **s))
            .map(|(i, _)| i)
    })
}

/// `at` moved as little as needed for a window of `size` to lie inside
/// `screen` (a work area); a window larger than the work area keeps its top
/// left corner on it, so that its caption can be reached.
pub(crate) fn clamp_corner(at: (i32, i32), size: (i32, i32), screen: Frame) -> (i32, i32) {
    let right = screen[0].saturating_add(screen[2]).saturating_sub(size.0);
    let bottom = screen[1].saturating_add(screen[3]).saturating_sub(size.1);
    (
        at.0.min(right).max(screen[0]),
        at.1.min(bottom).max(screen[1]),
    )
}

/// The corner of a window of `size` centred on `screen`.
pub(crate) fn centred(size: (i32, i32), screen: Frame) -> (i32, i32) {
    (
        screen[0] + ((screen[2] - size.0) / 2).max(0),
        screen[1] + ((screen[3] - size.1) / 2).max(0),
    )
}

/// The client area in pixels that holds `want` cells: `client` holds
/// `cells` now, at `cell` pixels a cell, so it changes by whole cells and
/// keeps the padding and the tab strip as they are.
pub(crate) fn grid_pixels(
    client: (u32, u32),
    cells: (u32, u32),
    cell: (u32, u32),
    want: (u16, u16),
) -> (u32, u32) {
    let one = |now: u32, have: u32, size: u32, want: u16| -> u32 {
        let delta = (i64::from(want) - i64::from(have)) * i64::from(size.max(1));
        let px = (i64::from(now) + delta).max(1);
        u32::try_from(px).unwrap_or(u32::MAX)
    };
    (
        one(client.0, cells.0, cell.0, want.0),
        one(client.1, cells.1, cell.1, want.1),
    )
}

/// A window of `size` (frame, pixels) bounded by `screen` (a work area).
pub(crate) fn window_within(size: (i32, i32), screen: Frame) -> (i32, i32) {
    (size.0.min(screen[2]).max(1), size.1.min(screen[3]).max(1))
}

/// What a plugin hears of an applied layout: how many windows opened, or
/// that it did not open. The report's own sentences and the lines of the
/// file's errors are the user's (they can name sessions, programs and
/// folders): a plugin does not hear them. The same as on Linux and macOS.
pub(crate) fn layout_answer(report: &LayoutReport) -> Result<WindowAnswer, WindowError> {
    match report.outcome {
        LayoutOutcome::Done => Ok(WindowAnswer::Count(
            u32::try_from(report.windows.len()).unwrap_or(u32::MAX),
        )),
        LayoutOutcome::Errors => Err(WindowError::Invalid(
            "the layout file has errors".to_owned(),
        )),
        LayoutOutcome::Refused => Err(WindowError::Other("the layout was not opened".to_owned())),
        LayoutOutcome::Failed => Err(WindowError::Other(
            "a window of the layout could not be opened".to_owned(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_ipc::LayoutWindowReport;

    const MAIN: Frame = [0, 0, 1920, 1040];
    const RIGHT: Frame = [1920, 0, 2560, 1400];

    // Broken: a support answer that claimed workspaces or tiling, or left
    // out a part Windows can set, would fail here.
    #[test]
    fn a_window_can_be_placed_but_never_on_a_virtual_desktop() {
        let s = support();
        assert_eq!(s.desktop, "Windows");
        for set in [s.before_show, s.after_show] {
            assert!(!set.has(Parts::WORKSPACE));
            for part in [
                Parts::STATE,
                Parts::SIZE,
                Parts::MONITOR,
                Parts::FLOATING,
                Parts::POSITION,
            ] {
                assert!(set.has(part));
            }
        }
        assert_eq!(s.read, Parts(Parts::STATE | Parts::SIZE | Parts::MONITOR));
        assert!(s.note.contains("virtual desktop"));
        assert!(s.note.contains("snap"));
    }

    // Broken: a request for only a workspace or only tiling that was
    // answered as done (or with an empty set and no reason) would fail.
    #[test]
    fn asking_only_for_what_windows_cannot_do_is_refused_with_the_reason() {
        let only_ws = WindowWant {
            workspace: Some("2".into()),
            ..WindowWant::default()
        };
        assert_eq!(
            refused(&only_ws),
            Some(WindowError::Unsupported(NO_WORKSPACE.to_owned()))
        );
        let tiled = WindowWant {
            floating: Some(false),
            position: Some((10, 10)),
            ..WindowWant::default()
        };
        assert_eq!(
            refused(&tiled),
            Some(WindowError::Unsupported(NO_TILING.to_owned()))
        );
        let both = WindowWant {
            workspace: Some("work".into()),
            floating: Some(false),
            ..WindowWant::default()
        };
        assert_eq!(
            refused(&both),
            Some(WindowError::Unsupported(format!(
                "{NO_WORKSPACE}; {NO_TILING}"
            )))
        );
        // With something Windows can do, the rest is done.
        let mixed = WindowWant {
            workspace: Some("2".into()),
            state: Some(WindowShown::Maximized),
            ..WindowWant::default()
        };
        assert_eq!(refused(&mixed), None);
        assert_eq!(refused(&WindowWant::default()), None);
    }

    // Broken: a maximised window reported as full screen (or the reverse)
    // would fail.
    #[test]
    fn full_screen_wins_over_maximised() {
        assert_eq!(shown(true, true), WindowShown::Fullscreen);
        assert_eq!(shown(false, true), WindowShown::Maximized);
        assert_eq!(shown(false, false), WindowShown::Normal);
    }

    // Broken: a session window that the plugin named being moved to a
    // monitor or a position would fail.
    #[test]
    fn a_window_of_a_named_session_gets_its_state_and_size_only() {
        let want = WindowWant {
            workspace: Some("2".into()),
            monitor: Some("DISPLAY2".into()),
            state: Some(WindowShown::Maximized),
            size: Some((80, 24)),
            floating: Some(true),
            position: Some((10, 20)),
        };
        let kept = for_new_window(&want, true);
        assert_eq!(kept.asked(), Parts(Parts::STATE | Parts::SIZE));
        assert_eq!(for_new_window(&want, false), want);
    }

    // Broken: an answer naming a part the window does not show (or ever a
    // workspace) would fail.
    #[test]
    fn an_answer_names_only_what_the_window_shows() {
        let want = WindowWant {
            workspace: Some("2".into()),
            monitor: Some("DISPLAY1".into()),
            state: Some(WindowShown::Normal),
            size: Some((80, 24)),
            floating: Some(true),
            position: Some((10, 20)),
        };
        let seen = Seen {
            state: WindowShown::Normal,
            cells: Some((80, 24)),
            screen: Some("DISPLAY1".into()),
            corner: Some((10, 20)),
        };
        assert_eq!(placed(&want, &seen), Parts(Parts::ALL & !Parts::WORKSPACE));
        let other = Seen {
            state: WindowShown::Maximized,
            cells: Some((80, 23)),
            screen: Some("DISPLAY2".into()),
            corner: Some((10, 25)),
        };
        assert_eq!(placed(&want, &other), Parts(Parts::FLOATING));
        assert_eq!(placed(&WindowWant::default(), &seen), Parts(0));
        let tiled = WindowWant {
            floating: Some(false),
            position: Some((10, 20)),
            ..WindowWant::default()
        };
        assert_eq!(placed(&tiled, &seen), Parts(0));
        assert_eq!(position_of(&tiled), None);
    }

    // Broken: an answer given before the window shows the state asked for,
    // or one that waits past the deadline, would fail.
    #[test]
    fn an_answer_waits_for_the_state_and_the_size_but_not_past_the_deadline() {
        let want = WindowWant {
            state: Some(WindowShown::Fullscreen),
            size: Some((80, 24)),
            ..WindowWant::default()
        };
        let not_yet = Seen {
            state: WindowShown::Normal,
            cells: Some((80, 24)),
            ..Seen::default()
        };
        let there = Seen {
            state: WindowShown::Fullscreen,
            ..not_yet.clone()
        };
        assert!(!settled(&want, &there, Duration::from_millis(100)));
        assert!(settled(&want, &there, SETTLE));
        assert!(!settled(&want, &not_yet, Duration::from_secs(1)));
        assert!(settled(&want, &not_yet, DEADLINE));
        let moved = WindowWant {
            monitor: Some("DISPLAY1".into()),
            position: Some((5, 5)),
            ..WindowWant::default()
        };
        assert!(settled(&moved, &Seen::default(), SETTLE));
    }

    // Broken: a device name kept with its prefix or with characters a
    // record refuses, or an empty name, would fail.
    #[test]
    fn a_monitor_is_named_after_its_device() {
        assert_eq!(monitor_name("\\\\.\\DISPLAY1", 0), "DISPLAY1");
        assert_eq!(monitor_name("DISPLAY12", 3), "DISPLAY12");
        assert_eq!(monitor_name("\\\\.\\", 1), "display-2");
        assert_eq!(monitor_name("\\\\.\\DIS PLAY\u{7}3", 0), "DISPLAY3");
        assert!(crabitty_core::window_registry::place_name_ok(
            &monitor_name("\\\\.\\DISPLAY7", 6)
        ));
    }

    // Broken: a corner placed on the wrong monitor of two would fail.
    #[test]
    fn a_corner_goes_on_the_named_monitor_else_the_one_it_overlaps_most() {
        let screens = [MAIN, RIGHT];
        assert_eq!(screen_for((100, 100), (800, 600), &screens, None), Some(0));
        assert_eq!(screen_for((1800, 100), (800, 600), &screens, None), Some(1));
        assert_eq!(
            screen_for((100, 100), (800, 600), &screens, Some(1)),
            Some(1)
        );
        assert_eq!(screen_for((9000, 50), (10, 10), &screens, None), Some(1));
        assert_eq!(screen_for((-900, 50), (10, 10), &screens, None), Some(0));
        assert_eq!(screen_for((100, 100), (8, 6), &screens, Some(7)), Some(0));
        assert_eq!(screen_for((0, 0), (8, 6), &[], None), None);
    }

    // Broken: a window left off screen, or one larger than the work area
    // whose caption went above it, would fail.
    #[test]
    fn a_corner_is_clamped_into_the_work_area() {
        assert_eq!(clamp_corner((40, 60), (800, 600), MAIN), (40, 60));
        assert_eq!(clamp_corner((1500, 900), (800, 600), MAIN), (1120, 440));
        assert_eq!(clamp_corner((-50, -50), (800, 600), MAIN), (0, 0));
        assert_eq!(clamp_corner((300, 300), (3000, 2000), MAIN), (0, 0));
        assert_eq!(clamp_corner((9000, 10), (800, 600), RIGHT), (3680, 10));
        assert_eq!(centred((920, 440), MAIN), (500, 300));
        assert_eq!(centred((4000, 4000), MAIN), (0, 0));
    }

    // Broken: a size that is not a whole number of cells away from the
    // current one would fail.
    #[test]
    fn a_grid_changes_the_client_area_by_whole_cells() {
        assert_eq!(
            grid_pixels((1300, 800), (80, 24), (16, 32), (100, 30)),
            (1620, 992)
        );
        assert_eq!(
            grid_pixels((1300, 800), (80, 24), (16, 32), (2, 1)),
            (52, 64)
        );
        assert_eq!(grid_pixels((10, 10), (80, 24), (16, 32), (2, 1)), (1, 1));
        assert_eq!(
            grid_pixels((1300, 800), (80, 24), (0, 0), (81, 25)),
            (1301, 801)
        );
        assert_eq!(window_within((3000, 900), MAIN), (1920, 900));
        assert_eq!(window_within((0, 0), MAIN), (1, 1));
    }

    // Broken: a plugin hearing the user's own sentences or file lines, or
    // a wrong count, would fail.
    #[test]
    fn a_plugin_hears_how_many_windows_of_a_layout_opened_or_why_none() {
        let done = LayoutReport {
            outcome: LayoutOutcome::Done,
            windows: vec![LayoutWindowReport::default(), LayoutWindowReport::default()],
            ..LayoutReport::default()
        };
        assert_eq!(layout_answer(&done), Ok(WindowAnswer::Count(2)));
        let failed = LayoutReport {
            outcome: LayoutOutcome::Failed,
            message: "The session work exists already.".to_owned(),
            ..LayoutReport::default()
        };
        assert_eq!(
            layout_answer(&failed),
            Err(WindowError::Other(
                "a window of the layout could not be opened".to_owned()
            ))
        );
        let refused = LayoutReport {
            outcome: LayoutOutcome::Refused,
            ..LayoutReport::default()
        };
        assert_eq!(
            layout_answer(&refused),
            Err(WindowError::Other("the layout was not opened".to_owned()))
        );
        let errors = LayoutReport {
            outcome: LayoutOutcome::Errors,
            details: vec!["line 3: a secret path".to_owned()],
            ..LayoutReport::default()
        };
        assert_eq!(
            layout_answer(&errors),
            Err(WindowError::Invalid(
                "the layout file has errors".to_owned()
            ))
        );
    }
}
