//! Windows: an example for the window interfaces of API 1.2.
//!
//! - `windows.read`: the number of open windows in the status bar, kept
//!   current by window events, and a log line when windows of the last run
//!   can be brought back;
//! - `windows.manage`: an action that opens a wide window and tells which
//!   parts of the wanted place the window really got.
//!
//! No call here closes, hides or focuses a window: the interface has none.

use crabitty_plugin_sdk::ui::Status;
use crabitty_plugin_sdk::windows::{self, Parts, Placement, WindowEvent};
use crabitty_plugin_sdk::{ActionContext, Activation, Plugin, Result, log};

struct Windows;

/// The status item follows the number of windows.
fn refresh() -> Result<()> {
    let count = windows::list()?.len();
    Status::new(format!("{count} windows")).set("count")
}

/// The parts in `parts` by name, for the log.
fn names(parts: Parts) -> String {
    let all = [
        (Parts::WORKSPACE, "workspace"),
        (Parts::MONITOR, "monitor"),
        (Parts::STATE, "state"),
        (Parts::SIZE, "size"),
        (Parts::FLOATING, "floating"),
        (Parts::POSITION, "position"),
    ];
    let got: Vec<&str> = all
        .iter()
        .filter(|(part, _)| windows::has(parts, *part))
        .map(|(_, name)| *name)
        .collect();
    if got.is_empty() {
        "nothing".to_owned()
    } else {
        got.join(", ")
    }
}

/// Opens a window 120 columns wide where the desktop lets a new window
/// have a size, and tells what the window got.
fn open() -> Result<()> {
    let can = windows::can_place()?;
    if !can.note.is_empty() {
        log::info(&can.note);
    }
    // Ask only for what a new window can get here: the answer names the
    // parts that were confirmed, so nothing has to be guessed.
    let sized = windows::has(can.set_before_show, Parts::SIZE);
    let want = Placement {
        workspace: None,
        monitor: None,
        state: None,
        columns: sized.then_some(120),
        rows: sized.then_some(30),
        floating: None,
        position: None,
    };
    let opened = windows::open_profile(None, Some(want))?;
    log::info(&format!(
        "window {} opened with pane {}: got {}",
        opened.window,
        opened.pane,
        names(opened.placed)
    ));
    refresh()
}

impl Plugin for Windows {
    fn activate(info: Activation) -> std::result::Result<(), String> {
        log::info(&format!("activated by {}", info.reason));
        // Without `windows.read` the plugin still loads; it has no count.
        if let Err(e) = refresh() {
            log::warn(&format!("no window count: {e}"));
        }
        Ok(())
    }

    fn run_action(
        id: String,
        _argument: Option<String>,
        _context: ActionContext,
    ) -> std::result::Result<(), String> {
        let done = match id.as_str() {
            "open" => open(),
            other => return Err(format!("unknown action {other}")),
        };
        done.map_err(|e| {
            log::warn(&format!("{id}: {e}"));
            e.to_string()
        })
    }

    fn on_window_event(event: WindowEvent) {
        match event {
            WindowEvent::Opened(_) | WindowEvent::Closed(_) => {
                if let Err(e) = refresh() {
                    log::warn(&format!("no window count: {e}"));
                }
            }
            WindowEvent::RestoreAvailable(count) => {
                log::info(&format!(
                    "{count} windows of the last run can be brought back"
                ));
            }
            WindowEvent::Changed(_) | WindowEvent::Focused(_) => {}
        }
    }
}

crabitty_plugin_sdk::export!(Windows);
