//! What each window holds, one file per window, for a test that drives the
//! real program from outside (`tests/moves_e2e.rs`), only while the test
//! variable [`variable`] names a folder. Moving tabs between windows needs
//! more than one window's facts, and where a window draws its tabs, which
//! nothing outside the process can read otherwise.
//!
//! What it exposes, and nothing else: the window's id, whether it is a
//! session window, how many tabs it has and which is selected, where the
//! strip and each shown tab are (client pixels), the ids of its panes and
//! the rows of the focused pane. As with `view_report`, nothing is written
//! without the variable, and only builds with debug assertions (the ones
//! the tests run) honour it: no installed program can be made to write
//! its screen into a file through its environment.
//!
//! Each window writes `<handle in hex>.txt` in the folder after a frame
//! whose facts changed, and removes it when it closes; the last line is
//! `end`, so a reader that met a half-written file tries again.

use std::path::PathBuf;
use std::sync::OnceLock;

/// The test variable: the folder to write into.
pub(crate) fn variable() -> String {
    format!("{}_TEST_WINDOW_REPORT", crabitty_brand::ENV_PREFIX)
}

/// What one window holds.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Facts {
    /// The window's id in the process.
    pub id: u64,
    /// A session window.
    pub session: bool,
    /// How many tabs it has.
    pub tabs: usize,
    /// The selected tab's place among them.
    pub active: Option<usize>,
    /// The strip: x, y, width, height.
    pub strip: [u32; 4],
    /// Each shown tab: its place among the tabs, its id, its box.
    pub shown: Vec<(usize, u64, [u32; 4])>,
    /// The panes of its tabs.
    pub panes: Vec<u64>,
    /// The focused pane's rows.
    pub rows: Vec<String>,
}

/// One line's value: no line breaks.
fn one_line(s: &str) -> String {
    s.replace(['\r', '\n'], " ")
}

fn rect(r: [u32; 4]) -> String {
    format!("{} {} {} {}", r[0], r[1], r[2], r[3])
}

/// The report's text.
pub(crate) fn text(f: &Facts) -> String {
    let mut out = String::new();
    out.push_str(&format!("window {}\n", f.id));
    out.push_str(&format!("session {}\n", f.session));
    out.push_str(&format!("tabs {}\n", f.tabs));
    if let Some(a) = f.active {
        out.push_str(&format!("active {a}\n"));
    }
    out.push_str(&format!("strip {}\n", rect(f.strip)));
    for (i, id, r) in &f.shown {
        out.push_str(&format!("tab {i} {id} {}\n", rect(*r)));
    }
    let panes: Vec<String> = f.panes.iter().map(u64::to_string).collect();
    out.push_str(&format!("panes {}\n", panes.join(",")));
    for r in &f.rows {
        out.push_str(&format!("row {}\n", one_line(r)));
    }
    out.push_str("end\n");
    out
}

/// The file name of the window with raw handle `hwnd`.
pub(crate) fn file_name(hwnd: isize) -> String {
    format!("{:x}.txt", hwnd as usize)
}

/// The folder the variable names, read once per process; only in a build
/// with debug assertions.
fn folder() -> Option<&'static PathBuf> {
    if !cfg!(debug_assertions) {
        return None;
    }
    static FOLDER: OnceLock<Option<PathBuf>> = OnceLock::new();
    FOLDER
        .get_or_init(|| {
            std::env::var_os(variable())
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .as_ref()
}

/// The facts of `t` as the report says them.
pub(crate) fn facts(t: &crabitty_core::TerminalWindow) -> Facts {
    let tabs = t.tabs();
    let active = t.active_tab();
    let layout = t.strip_layout();
    let shown = layout
        .tabs
        .iter()
        .filter_map(|(id, r, _)| Some((tabs.iter().position(|x| x == id)?, id.0, *r)))
        .collect();
    let rows = if t.view_facts().is_some() {
        Vec::new()
    } else {
        let p = t.pane().lock();
        (0..p.size().rows)
            .filter_map(|r| p.grid().active_row(r))
            .map(|r| r.text().trim_end().to_owned())
            .collect()
    };
    Facts {
        id: t.id().0,
        session: t.is_session(),
        tabs: tabs.len(),
        active: tabs.iter().position(|x| *x == active),
        strip: layout.strip,
        shown,
        panes: t.pane_ids().into_iter().map(|p| p.0).collect(),
        rows,
    }
}

/// After a frame of the window with raw handle `hwnd`: its report, when
/// the test variable is set and what it says changed since `last`.
pub(crate) fn after_frame(t: &crabitty_core::TerminalWindow, hwnd: isize, last: &mut String) {
    let Some(dir) = folder() else {
        return;
    };
    let report = text(&facts(t));
    if *last == report {
        return;
    }
    if std::fs::write(dir.join(file_name(hwnd)), &report).is_ok() {
        *last = report;
    }
}

/// The window with raw handle `hwnd` closed: its report goes.
pub(crate) fn closed(hwnd: isize) {
    if let Some(dir) = folder() {
        let _ = std::fs::remove_file(dir.join(file_name(hwnd)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_report_says_tabs_places_panes_and_rows_and_ends_with_end() {
        // Broken, the test that moves tabs from outside would count the
        // wrong number of tabs, press beside a tab, lose a pane's id, take
        // a half-written file as whole, or see a line break in a row.
        let f = Facts {
            id: 7,
            session: false,
            tabs: 2,
            active: Some(1),
            strip: [0, 0, 800, 36],
            shown: vec![(0, 11, [10, 0, 120, 36]), (1, 12, [130, 0, 120, 36])],
            panes: vec![3, 4],
            rows: vec!["PS C:\\> echo\r\nok".into()],
        };
        assert_eq!(
            text(&f).lines().collect::<Vec<_>>(),
            [
                "window 7",
                "session false",
                "tabs 2",
                "active 1",
                "strip 0 0 800 36",
                "tab 0 11 10 0 120 36",
                "tab 1 12 130 0 120 36",
                "panes 3,4",
                "row PS C:\\> echo  ok",
                "end",
            ]
        );
        let empty = text(&Facts::default());
        assert_eq!(
            empty,
            "window 0\nsession false\ntabs 0\nstrip 0 0 0 0\npanes \nend\n"
        );
    }

    #[test]
    fn each_window_has_its_own_file_and_the_variable_its_prefix() {
        // Broken, two windows would write into one file and the test would
        // read one window's facts as the other's.
        assert_ne!(file_name(0x10), file_name(0x20));
        assert_eq!(file_name(0xab), "ab.txt");
        assert!(variable().starts_with(crabitty_brand::ENV_PREFIX));
        assert!(variable().ends_with("_TEST_WINDOW_REPORT"));
    }
}
