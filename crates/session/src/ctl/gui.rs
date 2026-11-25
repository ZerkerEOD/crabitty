//! How a command reaches the running window instance of this desktop
//! session: its open windows that are not sessions yet (`ls`), and the
//! hand-over of one to the session service (`promote`, and `attach -t` on
//! such a window). [`Gui`] is the seam; [`Live`] asks over the instance's
//! own local socket, the one a second launch uses.
//!
//! Without `-t` the instance works out which window the command runs in:
//! it reads the process id of the socket's peer from the system, never
//! from the request, and follows that process's parents to a program one
//! of its windows started. That is a hint against confusion, not a
//! permission: every process of this user may ask.

use crabitty_ipc::{IpcError, PromoteWindow, Request, Response, WindowInfo};
use crabitty_session_proto::text::{MESSAGE_MAX, sanitize};

/// The running window instance, as the commands ask it.
pub(crate) trait Gui {
    /// Its open windows that are not sessions yet. `None` when no
    /// instance answers the question: none runs, it is another version,
    /// or it did not answer in time.
    fn windows(&self) -> Option<Vec<WindowInfo>>;

    /// Hands a window over; the session's name, or the reason to print.
    fn promote(&self, ask: &PromoteWindow) -> Result<String, String>;
}

/// No instance: what a connector without one answers.
pub(crate) struct NoGui;

impl Gui for NoGui {
    fn windows(&self) -> Option<Vec<WindowInfo>> {
        None
    }

    fn promote(&self, _: &PromoteWindow) -> Result<String, String> {
        Err(no_instance())
    }
}

fn no_instance() -> String {
    format!(
        "no running {} window was found",
        crabitty_brand::PRODUCT_NAME
    )
}

/// The instance behind the local socket of this desktop session.
pub(crate) struct Live;

impl Gui for Live {
    fn windows(&self) -> Option<Vec<WindowInfo>> {
        match crabitty_ipc::connect(&Request::Windows, env!("CARGO_PKG_VERSION")) {
            Ok(Response::Windows(list)) => Some(list),
            _ => None,
        }
    }

    fn promote(&self, ask: &PromoteWindow) -> Result<String, String> {
        let request = Request::Promote {
            window: ask.window.clone(),
            keep_open: ask.keep_open,
            name: ask.name.clone(),
            nested: ask.nested,
        };
        match crabitty_ipc::connect(&request, env!("CARGO_PKG_VERSION")) {
            Ok(Response::Promoted(name)) => Ok(name),
            // The reason is the instance's text; a title or a name in it
            // is what a program wrote.
            Ok(Response::Failed(why)) => Err(sanitize(&why, MESSAGE_MAX)),
            Ok(Response::Done | Response::Windows(_) | Response::Inside(_)) => Err(format!(
                "the running {} gave an answer that does not fit the request",
                crabitty_brand::PRODUCT_NAME
            )),
            Err(IpcError::NoInstance | IpcError::Unsupported) => Err(no_instance()),
            Err(IpcError::Incompatible) => Err(format!(
                "the running {} is a different version and cannot be asked",
                crabitty_brand::PRODUCT_NAME
            )),
            Err(IpcError::Unresponsive) => Err(format!(
                "the running {} did not answer in time; `{} ls` shows whether the window became a session",
                crabitty_brand::PRODUCT_NAME,
                crabitty_brand::BINARY_NAME
            )),
            Err(e) => Err(sanitize(&e.to_string(), MESSAGE_MAX)),
        }
    }
}

/// The open window a `-t` target means, as a session's target resolves
/// (spec 8.2): the window of that name, else the only one whose name
/// starts with it. `Ok(None)`: no open window matches. `Err`: several do;
/// the message lists them.
pub(crate) fn named_window(windows: &[WindowInfo], target: &str) -> Result<Option<String>, String> {
    if windows.iter().any(|w| w.name == target) {
        return Ok(Some(target.to_owned()));
    }
    let mut found: Vec<&str> = windows
        .iter()
        .map(|w| w.name.as_str())
        .filter(|n| n.starts_with(target))
        .collect();
    match found.len() {
        0 => Ok(None),
        1 => Ok(Some(found[0].to_owned())),
        _ => {
            found.sort_unstable();
            Err(format!(
                "ambiguous window prefix; candidates: {}",
                found.join(", ")
            ))
        }
    }
}
