//! How a command reaches the running window instance of this desktop
//! session: its open windows that are not sessions yet (`ls`), and the
//! hand-over of one to the session service (`promote`, and `attach -t` on
//! such a window), and, for the terminal client, whether it runs in one of
//! those windows and the request to show its session in a window instead.
//! [`Gui`] is the seam; [`Live`] asks over the instance's own local socket,
//! the one a second launch uses.
//!
//! Without `-t` the instance works out which window the command runs in:
//! it reads the process id of the socket's peer from the system, never
//! from the request, and follows that process's parents to a program one
//! of its windows started. That is a hint against confusion, not a
//! permission: every process of this user may ask.

use crabitty_ipc::{IpcError, OpenSessionRequest, PromoteWindow, Request, Response, WindowInfo};
use crabitty_session_proto::text::{MESSAGE_MAX, sanitize};

/// The running window instance, as the commands ask it.
pub(crate) trait Gui {
    /// Its open windows that are not sessions yet. `None` when no
    /// instance answers the question: none runs, it is another version,
    /// or it did not answer in time.
    fn windows(&self) -> Option<Vec<WindowInfo>>;

    /// Hands a window over; the session's name, or the reason to print.
    fn promote(&self, ask: &PromoteWindow) -> Result<String, String>;

    /// Whether this process runs in one of the instance's open windows
    /// that are not sessions. The instance reads the asking process from
    /// its socket; `false` whenever no instance says yes.
    fn inside(&self) -> bool {
        false
    }

    /// Asks the instance to show a session in a window. `Ok` once it took
    /// the request; else the reason to show.
    fn open_session(&self, _ask: &OpenSessionRequest) -> Result<(), String> {
        Err(no_instance())
    }
}

/// Why the terminal client's session is not shown in a window after all:
/// the instance no longer finds the client in one of its windows.
pub(crate) fn not_inside() -> String {
    format!(
        "this terminal is not an open {} window",
        crabitty_brand::PRODUCT_NAME
    )
}

/// The terminal client's "open as a window": the session `name` of the
/// local session service in a window of the instance the client runs in,
/// with the client's role and view. Asked again here, at the moment of
/// the request, whether the client still runs in one of its windows: a
/// window that could not appear in front of the user is not asked for.
pub(crate) fn open_as_window(
    gui: &dyn Gui,
    name: &str,
    read_only: bool,
    independent: bool,
) -> Result<(), String> {
    if name.is_empty() {
        return Err("the session's name is not known yet".into());
    }
    if !gui.inside() {
        return Err(not_inside());
    }
    gui.open_session(&OpenSessionRequest {
        session: Some(name.to_owned()),
        read_only,
        independent,
        ..OpenSessionRequest::default()
    })
}

/// What an instance that could not be asked says, apart from one that did
/// not answer in time.
fn not_asked(e: &IpcError) -> String {
    match e {
        IpcError::NoInstance | IpcError::Unsupported => no_instance(),
        IpcError::Incompatible => format!(
            "the running {} is a different version and cannot be asked",
            crabitty_brand::PRODUCT_NAME
        ),
        e => sanitize(&e.to_string(), MESSAGE_MAX),
    }
}

fn misfit() -> String {
    format!(
        "the running {} gave an answer that does not fit the request",
        crabitty_brand::PRODUCT_NAME
    )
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
            Ok(
                Response::Done
                | Response::Windows(_)
                | Response::Inside(_)
                | Response::LayoutApplied(_)
                | Response::LayoutSaved(_),
            ) => Err(misfit()),
            Err(IpcError::Unresponsive) => Err(format!(
                "the running {} did not answer in time; `{} ls` shows whether the window became a session",
                crabitty_brand::PRODUCT_NAME,
                crabitty_brand::BINARY_NAME
            )),
            Err(e) => Err(not_asked(&e)),
        }
    }

    fn inside(&self) -> bool {
        matches!(
            crabitty_ipc::connect(&Request::Inside, env!("CARGO_PKG_VERSION")),
            Ok(Response::Inside(true))
        )
    }

    fn open_session(&self, ask: &OpenSessionRequest) -> Result<(), String> {
        let request = Request::OpenSession(ask.clone());
        match crabitty_ipc::connect(&request, env!("CARGO_PKG_VERSION")) {
            Ok(Response::Done) => Ok(()),
            Ok(Response::Failed(why)) => Err(sanitize(&why, MESSAGE_MAX)),
            Ok(
                Response::Windows(_)
                | Response::Promoted(_)
                | Response::Inside(_)
                | Response::LayoutApplied(_)
                | Response::LayoutSaved(_),
            ) => Err(misfit()),
            Err(IpcError::Unresponsive) => Err(format!(
                "the running {} did not answer in time",
                crabitty_brand::PRODUCT_NAME
            )),
            Err(e) => Err(not_asked(&e)),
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
