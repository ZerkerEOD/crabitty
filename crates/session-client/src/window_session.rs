//! The requests of a window that is a session of the background session
//! service from its first frame (feature `CLIENT_ENV`): its environment for
//! the panes it asks for ([`Connection::send_window_env`]) and a session
//! made from a whole layout ([`Connection::new_session_layout`]). Both are
//! sent on a connection that is not attached; the window attaches to the
//! session it got with `Attach{Id}`.
//!
//! A tab that leaves its session (`BreakTab`) is sent by a connection that
//! is attached to that session; its answer is `SessionBuilt`, as for a
//! layout. An attached window sends it through its link
//! (`SessionLink::break_tab`) and gets `SessionUpdate::TabBroken`.

use std::ffi::OsString;

use crabitty_session_proto::ids::{PaneId, SessionId, TabId};
use crabitty_session_proto::intent::Launch;
use crabitty_session_proto::layout::LayoutDoc;
use crabitty_session_proto::msg::ControlMsg;
use crabitty_session_proto::window_session::{
    PRELUDES_TOTAL_MAX, check_env, fit_preludes, service_owned,
};
use crabitty_session_proto::{ProtoError, features, text};

use crate::{ClientError, Connection};

/// [`ClientError::Unsupported`]'s text for a service without the bit:
/// nothing was sent.
pub const NO_WINDOW_SESSIONS: &str =
    "the background session service is older and cannot take a window's environment or layout";

/// [`ClientError::Unsupported`]'s text for a service without the bit
/// `PRELUDE` asked for a session whose panes have kept text: nothing was
/// sent, and the window stays an ordinary window so that its text is
/// shown.
pub const NO_KEPT_TEXT: &str =
    "the background session service is older and cannot show a restored window's kept text";

/// What the panes of a session made from a layout show above their first
/// prompt ([`Connection::new_session_layout_with`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Prelude {
    /// Nothing.
    #[default]
    None,
    /// Lines a service without the feature may leave out (a restored
    /// window's lines about a program not started again or a folder that
    /// is gone): one per launch.
    Lines(Vec<Vec<u8>>),
    /// At least one pane's kept text, with those lines: one per launch. A
    /// service without the feature is not asked at all.
    KeptText(Vec<Vec<u8>>),
}

/// What a session made from a layout (or from a tab that left its session)
/// is: its id, its name and the ids the service gave its tabs and panes,
/// in the order of the request's document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Built {
    /// The session.
    pub session: SessionId,
    /// Its name (sanitised).
    pub name: String,
    /// Its tabs, in the order of the document's `tabs`.
    pub tabs: Vec<TabId>,
    /// Its panes, in the order of the document's `panes`.
    pub panes: Vec<PaneId>,
}

/// A process environment as a `ClientEnv` takes it: every variable whose
/// name and value are text, without the ones the service never takes
/// (its socket, the session and pane variables, the toolkit's). `None`
/// when the rest is over a limit of the message: the window then sends
/// nothing, and its panes get the service's environment, rather than a
/// part of its own.
#[must_use]
pub fn window_env(
    vars: impl IntoIterator<Item = (OsString, OsString)>,
) -> Option<Vec<(String, String)>> {
    let out: Vec<(String, String)> = vars
        .into_iter()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .filter(|(k, _)| !service_owned(k))
        .collect();
    check_env(&out).is_ok().then_some(out)
}

impl Connection {
    /// Sends the window's environment (`ClientEnv`, feature `CLIENT_ENV`)
    /// and waits for the service to take it. The panes this connection
    /// asks for from then on get it, in place of the service's own.
    ///
    /// # Errors
    /// [`ClientError::Unsupported`] with [`NO_WINDOW_SESSIONS`] from a
    /// service without the bit (nothing is sent); a list over a limit is
    /// refused before it is sent ([`ClientError::Protocol`]); the service's
    /// `Error` ([`ClientError::Daemon`]: `Forbidden` for a connection that
    /// may not send it, a service that runs as root among them).
    pub fn send_window_env(&mut self, vars: Vec<(String, String)>) -> Result<(), ClientError> {
        if self.server.features & features::CLIENT_ENV == 0 {
            return Err(ClientError::Unsupported(NO_WINDOW_SESSIONS));
        }
        match self.control(ControlMsg::ClientEnv { vars })? {
            ControlMsg::Done => Ok(()),
            _ => Err(ClientError::Protocol(ProtoError::Malformed("reply"))),
        }
    }

    /// Starts a session with every tab, split and parked pane of `layout`
    /// at once (`NewSessionLayout`, feature `CLIENT_ENV`), without
    /// attaching: `launches[i]` is what `layout.panes[i]` runs. The
    /// document's ids are this window's own; the answer has the service's.
    /// With `free_name`, a taken `name` becomes the next free one.
    ///
    /// # Errors
    /// [`ClientError::Unsupported`] with [`NO_WINDOW_SESSIONS`] from a
    /// service without the bit (nothing is sent); the service's `Error`
    /// ([`ClientError::Daemon`]: `Invalid` for a document it cannot use,
    /// `Exists`, `Limit`, `Forbidden`); a protocol error for an answer
    /// whose lists do not match the document.
    pub fn new_session_layout(
        &mut self,
        layout: LayoutDoc,
        name: Option<String>,
        free_name: bool,
        launches: Vec<Launch>,
    ) -> Result<Built, ClientError> {
        self.new_session_layout_with(layout, name, free_name, launches, Prelude::None)
    }

    /// [`Connection::new_session_layout`] with what each pane shows above
    /// its first prompt (`NewSessionLayout2`, feature `PRELUDE`): a
    /// restored window's kept text and its lines about a program not
    /// started again or a folder that is gone, `preludes[i]` for
    /// `launches[i]`, cut to the message's limit by their oldest rows
    /// ([`fit_preludes`]). A service without the bit gets
    /// `NewSessionLayout`: without the lines ([`Prelude::Lines`]), or not
    /// at all when a pane has kept text ([`Prelude::KeptText`]), which
    /// must not be lost.
    ///
    /// # Errors
    /// As [`Connection::new_session_layout`];
    /// [`ClientError::Unsupported`] with [`NO_KEPT_TEXT`] for kept text
    /// and a service without the bit (nothing is sent).
    pub fn new_session_layout_with(
        &mut self,
        layout: LayoutDoc,
        name: Option<String>,
        free_name: bool,
        launches: Vec<Launch>,
        prelude: Prelude,
    ) -> Result<Built, ClientError> {
        if self.server.features & features::CLIENT_ENV == 0 {
            return Err(ClientError::Unsupported(NO_WINDOW_SESSIONS));
        }
        let with_bit = self.server.features & features::PRELUDE != 0;
        let preludes = match prelude {
            Prelude::None => None,
            Prelude::Lines(_) if !with_bit => None,
            Prelude::KeptText(_) if !with_bit => {
                return Err(ClientError::Unsupported(NO_KEPT_TEXT));
            }
            Prelude::Lines(mut p) | Prelude::KeptText(mut p) => {
                // One per launch, whatever the caller gave.
                p.resize(launches.len(), Vec::new());
                fit_preludes(&mut p, PRELUDES_TOTAL_MAX);
                p.iter().any(|b| !b.is_empty()).then_some(p)
            }
        };
        let (tabs, panes) = (layout.tabs.len(), layout.panes.len());
        let request = match preludes {
            None => ControlMsg::NewSessionLayout {
                layout,
                name,
                free_name,
                launches,
            },
            Some(preludes) => ControlMsg::NewSessionLayout2 {
                layout,
                name,
                free_name,
                launches,
                preludes,
            },
        };
        let answer = self.control(request)?;
        match answer {
            ControlMsg::SessionBuilt {
                session,
                name,
                tabs: t,
                panes: p,
            } if t.len() == tabs && p.len() == panes => Ok(Built {
                session,
                name: text::sanitize(&name, text::NAME_MAX),
                tabs: t,
                panes: p,
            }),
            _ => {
                let e = ProtoError::Malformed("an answer that does not match the layout");
                self.wire.violation(&e);
                Err(ClientError::Protocol(e))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(k: &str, v: &str) -> (OsString, OsString) {
        (k.into(), v.into())
    }

    #[test]
    fn a_window_environment_leaves_out_what_the_service_keeps() {
        let p = crabitty_brand::ENV_PREFIX;
        let got = window_env([
            os("PATH", "/usr/bin"),
            os("GSK_RENDERER", "ngl"),
            os("GDK_DISABLE", "vulkan"),
            os(&format!("{p}_SESSION"), "x,1,2"),
            os(&format!("{p}_SESSIOND_SOCKET"), "/s"),
            os("EDITOR", "hx"),
        ])
        .expect("within the limits");
        assert_eq!(
            got,
            vec![
                ("PATH".to_owned(), "/usr/bin".to_owned()),
                ("EDITOR".to_owned(), "hx".to_owned())
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_variable_that_is_not_text_is_left_out() {
        use std::os::unix::ffi::OsStringExt;
        let got = window_env([
            (OsString::from("RAW"), OsString::from_vec(vec![0xff, 0xfe])),
            os("OK", "1"),
        ])
        .unwrap();
        assert_eq!(got, vec![("OK".to_owned(), "1".to_owned())]);
    }

    #[test]
    fn an_environment_over_a_limit_is_not_sent_at_all() {
        use crabitty_session_proto::window_session::{ENV_VALUE_MAX, ENV_VARS_MAX};
        let many = (0..=ENV_VARS_MAX).map(|i| os(&format!("V{i}"), ""));
        assert_eq!(window_env(many), None);
        assert_eq!(
            window_env([os("BIG", &"v".repeat(ENV_VALUE_MAX + 1))]),
            None
        );
        let most = (0..ENV_VARS_MAX).map(|i| os(&format!("V{i}"), ""));
        assert_eq!(window_env(most).map(|v| v.len()), Some(ENV_VARS_MAX));
    }
}
