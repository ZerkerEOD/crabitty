//! What a plugin's calls about windows (plugin API 1.2) can get on macOS,
//! decided without AppKit; `mac::plugin_windows` reads and sets the frames.
//!
//! - macOS lets an application give a window its size, its screen, its
//!   position and its state, before and after it is on screen. It does not
//!   let an application choose a Space, so a workspace is never set, and
//!   every window floats: a window cannot be tiled.
//! - Zooming and full screen take a moment: an answer is given when the
//!   window shows what was asked, or after [`DEADLINE`] with what it shows
//!   then. A part is named in an answer only when the window is seen to
//!   have it.
//! - A position is AppKit's, as layout files and the record of windows
//!   hold it on macOS (`crate::placement`): the frame's lower left corner
//!   in points, counted from the lower left corner of the main screen.
//!   A position is clamped into the visible frame of its screen.
//! - A size is in cells: the content grows or shrinks by whole cells from
//!   what it is now, never past the screen's visible frame.

use std::time::Duration;

use crabitty_core::plugins::windows::{
    Parts, PlaceSupport, WindowAnswer, WindowError, WindowShown, WindowWant,
};
use crabitty_ipc::{LayoutOutcome, LayoutReport};

use crate::placement::Frame;

/// The first look at a window after a call changed it.
pub(crate) const SETTLE: Duration = Duration::from_millis(400);
/// The looks after that.
pub(crate) const TICK: Duration = Duration::from_millis(200);
/// The answer is given by then at the latest (the plugin host waits five
/// seconds for the whole call).
pub(crate) const DEADLINE: Duration = Duration::from_secs(3);

/// The desktop's name for a plugin.
pub(crate) const DESKTOP: &str = "macOS";
/// What a plugin is told is missing here.
pub(crate) const NOTE: &str = "On macOS an application cannot choose a Space, so a window is \
                               never put on a workspace, and a window cannot be tiled.";
/// A window a plugin asked for did not open (the shell's own sentence can
/// name a profile, a folder or a session: a plugin hears only this).
pub(crate) const NOT_OPENED: &str = "the window could not be opened";
/// The open windows could not be written as a layout (why is the user's
/// to read, not a plugin's).
pub(crate) const NOT_SAVED: &str = "the open windows cannot be saved as a layout";

/// What a plugin can do with windows here.
pub(crate) fn support() -> PlaceSupport {
    let set =
        Parts(Parts::STATE | Parts::SIZE | Parts::MONITOR | Parts::FLOATING | Parts::POSITION);
    PlaceSupport {
        desktop: DESKTOP.to_owned(),
        read: Parts(Parts::STATE | Parts::SIZE | Parts::MONITOR),
        before_show: set,
        after_show: set,
        note: NOTE.to_owned(),
    }
}

/// How a window shows, from its full screen bit and whether it is zoomed.
pub(crate) const fn shown(full: bool, zoomed: bool) -> WindowShown {
    if full {
        WindowShown::Fullscreen
    } else if zoomed {
        WindowShown::Maximized
    } else {
        WindowShown::Normal
    }
}

/// What is done for a window a plugin opens: a window that shows a
/// session the plugin named gets its state and size only, and is left
/// where macOS puts it (as on Linux).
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
    /// Normal, zoomed or full screen.
    pub state: WindowShown,
    /// Columns and rows as plugins see them.
    pub cells: Option<(u32, u32)>,
    /// The name of the screen it is on (`display-<n>`).
    pub screen: Option<String>,
    /// Its frame's lower left corner in whole points.
    pub corner: Option<(i32, i32)>,
}

/// The parts of `want` the window has, as `seen`. A workspace never.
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
/// state and the size asked for show (the screen and the position are set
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

/// How much of the rectangle `a` lies on the rectangle `b` (area in square
/// points, 0 when apart).
fn overlap(a: Frame, b: Frame) -> f64 {
    let w = (a[0] + a[2]).min(b[0] + b[2]) - a[0].max(b[0]);
    let h = (a[1] + a[3]).min(b[1] + b[3]) - a[1].max(b[1]);
    if w > 0.0 && h > 0.0 { w * h } else { 0.0 }
}

/// How far the point `p` is from the rectangle `r` (0 inside it).
fn distance(p: (f64, f64), r: Frame) -> f64 {
    let dx = (r[0] - p.0).max(p.0 - (r[0] + r[2])).max(0.0);
    let dy = (r[1] - p.1).max(p.1 - (r[1] + r[3])).max(0.0);
    dx.hypot(dy)
}

/// The screen a window of `size` with its corner at `at` goes on: the
/// screen named (its index in `screens`), else the one it overlaps most,
/// else the one nearest the corner. `None` without screens.
pub(crate) fn screen_for(
    at: (f64, f64),
    size: (f64, f64),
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
        .filter(|(_, a)| *a > 0.0)
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(i, _)| i);
    most.or_else(|| {
        screens
            .iter()
            .enumerate()
            .min_by(|a, b| distance(at, *a.1).total_cmp(&distance(at, *b.1)))
            .map(|(i, _)| i)
    })
}

/// `at` moved as little as needed for a window of `size` to lie inside
/// `screen` (its visible frame); a window larger than the screen keeps
/// its top left on the screen.
pub(crate) fn clamp_corner(at: (f64, f64), size: (f64, f64), screen: Frame) -> (f64, f64) {
    let x = at.0.min(screen[0] + screen[2] - size.0).max(screen[0]);
    // The top edge stays below the menu bar.
    let top = screen[1] + screen[3];
    let y = at.1.max(screen[1]).min(top - size.1);
    (x, y)
}

/// The corner of a window of `size` centred on `screen`.
pub(crate) fn centred(size: (f64, f64), screen: Frame) -> (f64, f64) {
    (
        screen[0] + ((screen[2] - size.0) / 2.0).max(0.0),
        screen[1] + ((screen[3] - size.1) / 2.0).max(0.0),
    )
}

/// The surface in pixels that holds `want` cells: `surface` holds `cells`
/// now, at `cell` pixels a cell, so it changes by whole cells and keeps
/// the padding and the tab strip as they are.
pub(crate) fn grid_pixels(
    surface: (u32, u32),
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
        one(surface.0, cells.0, cell.0, want.0),
        one(surface.1, cells.1, cell.1, want.1),
    )
}

/// `content` (points) bounded so that the window, `frame` points larger
/// than its content each way (title bar and edges), fits on `screen`.
pub(crate) fn content_within(content: (f64, f64), frame: (f64, f64), screen: Frame) -> (f64, f64) {
    (
        content.0.min(screen[2] - frame.0).max(1.0),
        content.1.min(screen[3] - frame.1).max(1.0),
    )
}

/// What a plugin hears of an applied layout: how many windows opened, or
/// that it did not open. The report's own sentences and the lines of the
/// file's errors are the user's (they can name sessions, programs and
/// folders): a plugin does not hear them. The same as on Linux.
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

    const MAIN: Frame = [0.0, 0.0, 1440.0, 875.0];
    const RIGHT: Frame = [1440.0, 0.0, 1920.0, 1055.0];

    #[test]
    fn a_window_can_be_placed_but_never_on_a_space() {
        let s = support();
        assert_eq!(s.desktop, "macOS");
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
        assert!(s.note.contains("Space"));
    }

    #[test]
    fn full_screen_wins_over_zoomed() {
        assert_eq!(shown(true, true), WindowShown::Fullscreen);
        assert_eq!(shown(false, true), WindowShown::Maximized);
        assert_eq!(shown(false, false), WindowShown::Normal);
    }

    #[test]
    fn a_window_of_a_named_session_gets_its_state_and_size_only() {
        let want = WindowWant {
            workspace: Some("2".into()),
            monitor: Some("display-1".into()),
            state: Some(WindowShown::Maximized),
            size: Some((80, 24)),
            floating: Some(true),
            position: Some((10, 20)),
        };
        let kept = for_new_window(&want, true);
        assert_eq!(kept.asked(), Parts(Parts::STATE | Parts::SIZE));
        assert_eq!(for_new_window(&want, false), want);
    }

    #[test]
    fn an_answer_names_only_what_the_window_shows() {
        let want = WindowWant {
            workspace: Some("2".into()),
            monitor: Some("display-1".into()),
            state: Some(WindowShown::Normal),
            size: Some((80, 24)),
            floating: Some(true),
            position: Some((10, 20)),
        };
        let seen = Seen {
            state: WindowShown::Normal,
            cells: Some((80, 24)),
            screen: Some("display-1".into()),
            corner: Some((10, 20)),
        };
        assert_eq!(placed(&want, &seen), Parts(Parts::ALL & !Parts::WORKSPACE));
        // Clamped, on another screen, still zoomed, a row short.
        let other = Seen {
            state: WindowShown::Maximized,
            cells: Some((80, 23)),
            screen: Some("display-2".into()),
            corner: Some((10, 25)),
        };
        assert_eq!(placed(&want, &other), Parts(Parts::FLOATING));
        // Nothing asked, nothing named; a tiled window is never one.
        assert_eq!(placed(&WindowWant::default(), &seen), Parts(0));
        let tiled = WindowWant {
            floating: Some(false),
            position: Some((10, 20)),
            ..WindowWant::default()
        };
        assert_eq!(placed(&tiled, &seen), Parts(0));
        assert_eq!(position_of(&tiled), None);
    }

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
        // A screen and a position are set at once: nothing to wait for.
        let moved = WindowWant {
            monitor: Some("display-1".into()),
            position: Some((5, 5)),
            ..WindowWant::default()
        };
        assert!(settled(&moved, &Seen::default(), SETTLE));
    }

    #[test]
    fn a_corner_goes_on_the_named_screen_else_the_one_it_overlaps_most() {
        let screens = [MAIN, RIGHT];
        assert_eq!(
            screen_for((100.0, 100.0), (800.0, 600.0), &screens, None),
            Some(0)
        );
        assert_eq!(
            screen_for((1300.0, 100.0), (800.0, 600.0), &screens, None),
            Some(1)
        );
        assert_eq!(
            screen_for((100.0, 100.0), (800.0, 600.0), &screens, Some(1)),
            Some(1)
        );
        // Off every screen: the nearest.
        assert_eq!(
            screen_for((5000.0, 50.0), (10.0, 10.0), &screens, None),
            Some(1)
        );
        assert_eq!(
            screen_for((-900.0, 50.0), (10.0, 10.0), &screens, None),
            Some(0)
        );
        // A name that is not there counts as none.
        assert_eq!(
            screen_for((100.0, 100.0), (8.0, 6.0), &screens, Some(7)),
            Some(0)
        );
        assert_eq!(screen_for((0.0, 0.0), (8.0, 6.0), &[], None), None);
    }

    #[test]
    fn a_corner_is_clamped_into_the_visible_frame() {
        // Inside: kept.
        assert_eq!(
            clamp_corner((40.0, 60.0), (800.0, 600.0), MAIN),
            (40.0, 60.0)
        );
        // Past the right and the top: moved back.
        assert_eq!(
            clamp_corner((1000.0, 500.0), (800.0, 600.0), MAIN),
            (640.0, 275.0)
        );
        // Below and left of the screen.
        assert_eq!(
            clamp_corner((-50.0, -50.0), (800.0, 600.0), MAIN),
            (0.0, 0.0)
        );
        // Larger than the screen: its top left stays on it.
        assert_eq!(
            clamp_corner((300.0, 0.0), (2000.0, 1000.0), MAIN),
            (0.0, -125.0)
        );
        // A screen beside the main one.
        assert_eq!(
            clamp_corner((5000.0, 10.0), (800.0, 600.0), RIGHT),
            (2560.0, 10.0)
        );
        assert_eq!(centred((440.0, 275.0), MAIN), (500.0, 300.0));
        assert_eq!(centred((2000.0, 2000.0), MAIN), (0.0, 0.0));
    }

    #[test]
    fn a_grid_changes_the_surface_by_whole_cells() {
        // 80 by 24 cells of 16 by 32 pixels in 1300 by 800 pixels.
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
    }

    #[test]
    fn content_never_grows_past_the_screen() {
        assert_eq!(
            content_within((800.0, 600.0), (0.0, 28.0), MAIN),
            (800.0, 600.0)
        );
        assert_eq!(
            content_within((2000.0, 900.0), (0.0, 28.0), MAIN),
            (1440.0, 847.0)
        );
        assert_eq!(
            content_within((10.0, 10.0), (0.0, 28.0), [0.0, 0.0, 0.0, 0.0]),
            (1.0, 1.0)
        );
    }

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
