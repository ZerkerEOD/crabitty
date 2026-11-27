//! Windows (API 1.2, WIT interfaces `windows` and `windows-guest`): the
//! windows of this process, where the desktop lets a window be put,
//! opening and placing windows, the windows of the last run and the
//! user's saved layouts. Events arrive through
//! [`crate::Plugin::on_window_event`].
//!
//! No function closes or hides a window, and a layout is always named,
//! never given as a path or as text. Each function has its own rate
//! limit; a call over it returns [`crate::Error::Limited`]. A host older
//! than API 1.2 does not know the capabilities these functions need, so
//! it refuses the manifest of a plugin that names one and never loads it.

use crate::error::{Result, r};
use crate::generated::crabitty::plugin::windows as wit;
use crate::types::WindowId;

pub use crate::generated::exports::crabitty::plugin::windows_guest::WindowEvent;
pub use wit::{
    Launch, LayoutInfo, OpenWindowRequest, Opened, Parts, PlaceSupport, Placement, WindowInfo,
    WindowKind, WindowState,
};

/// Whether `set` holds every part of `part`: `has(opened.placed,
/// Parts::WORKSPACE)`. Sets join with `|`, as in
/// `Parts::STATE | Parts::SIZE`.
pub fn has(set: Parts, part: Parts) -> bool {
    set.bits() & part.bits() == part.bits()
}

/// The windows of this process: what each is and where it is, without
/// titles and folders. Capability: `windows.read`.
pub fn list() -> Result<Vec<WindowInfo>> {
    r(wit::list_windows())
}

/// What this desktop lets the application do with a window. Capability:
/// `windows.read`.
pub fn can_place() -> Result<PlaceSupport> {
    r(wit::can_place())
}

/// Opens a window. The answer names the window, its first pane and the
/// parts of `request.want` the window really got. Capability:
/// `windows.manage`; with [`Launch::Argv`] also `pane.open:<program>`.
pub fn open(request: &OpenWindowRequest) -> Result<Opened> {
    r(wit::open_window(request))
}

/// Opens a window that starts a profile (`None`: the default profile).
/// Capability: `windows.manage`.
pub fn open_profile(profile: Option<&str>, want: Option<Placement>) -> Result<Opened> {
    open(&OpenWindowRequest {
        session: None,
        launch: profile.map(|p| Launch::Profile(p.to_owned())),
        cwd: None,
        want,
    })
}

/// Opens a window that shows a session of this computer's session
/// daemon. Capability: `windows.manage`.
pub fn open_session(session: &str, want: Option<Placement>) -> Result<Opened> {
    open(&OpenWindowRequest {
        session: Some(session.to_owned()),
        launch: None,
        cwd: None,
        want,
    })
}

/// Moves or resizes a window of this process; the answer holds the parts
/// that were done. Capability: `windows.manage`.
pub fn place(window: WindowId, want: &Placement) -> Result<Parts> {
    r(wit::place(window, want))
}

/// How many windows of the last run can be brought back. Capability:
/// `windows.read`.
pub fn restore_pending() -> Result<u32> {
    r(wit::restore_pending())
}

/// Brings back the windows of the last run; the answer is how many it
/// started to open. Capability: `windows.manage`.
pub fn restore() -> Result<u32> {
    r(wit::restore())
}

/// The user's saved layouts: names and counts, nothing of their content.
/// Capability: `windows.read`.
pub fn layouts() -> Result<Vec<LayoutInfo>> {
    r(wit::list_layouts())
}

/// Opens one of the user's saved layouts by name; the answer is how many
/// windows it opened. When the layout starts programs and the plugin is
/// not bundled, the user is asked first, and without a yes the call returns
/// [`crate::Error::Cancelled`]; a bundled plugin opens it without asking.
/// Capability: `windows.manage`.
pub fn apply_layout(name: &str) -> Result<u32> {
    r(wit::apply_layout(name))
}

/// Saves the open windows as a layout of this name. The file never says
/// which programs to start. Without `overwrite` a layout that exists
/// already is an error. Capability: `windows.manage`.
pub fn save_layout(name: &str, overwrite: bool) -> Result<()> {
    r(wit::save_layout(name, overwrite))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_set_has_a_part_only_when_every_bit_of_it_is_there() {
        let set = Parts::STATE | Parts::SIZE;
        assert!(has(set, Parts::SIZE));
        assert!(has(set, Parts::STATE | Parts::SIZE));
        assert!(!has(set, Parts::WORKSPACE));
        assert!(!has(set, Parts::SIZE | Parts::WORKSPACE));
        assert!(has(set, Parts::empty()));
        assert!(!has(Parts::empty(), Parts::MONITOR));
    }
}
