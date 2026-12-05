//! Who shows a session (feature `SHOWN`): every view the daemon has of
//! every session, so that the overview can mark a session as shown in this
//! window, in another window of the same program, in other clients or
//! nowhere, and can bring another program's window to the front instead of
//! opening a second view.
//!
//! A client that shows a session says which process and which window it is
//! (`ClientPlace`, after `Attached`): a random tag the process chose for its
//! life and a window number of its own. The daemon sends `SessionShown`
//! right after every `SessionTree` to a connection that negotiated the bit.
//! A client asks for another client's window to come forward with
//! `RaiseView` (answered `RaiseDone`); the daemon passes it on to that
//! client as `RaiseAsked`, with the activation token the asking window got
//! from its desktop, where it has one.
//!
//! # Peers from other accounts
//!
//! A view of a peer from another account ([`RosterWho::Account`]) never
//! carries its process, its window or a raise: they are `None`, `None` and
//! `false` for every reader, and a list that says otherwise is refused
//! whole by the codec. A reader that is a peer from another account gets
//! every view that way, the owner's included: the daemon passes the list
//! through [`strip_for_guest`] before it sends it to such a peer.
//!
//! Bodies are postcard with frozen structs, as in [`crate::msg`]: the order
//! of the fields and of the variants here is the wire order.

use serde::{Deserialize, Serialize};

use crate::ids::{ClientId, SessionId};
use crate::msg::{ClientKind, Role};
use crate::sharing::RosterWho;

/// Bytes of a process tag (`ClientPlace.process`): random, chosen once by
/// each client process.
pub const PROCESS_TAG_LEN: usize = 16;
/// Most sessions of one `SessionShown` (the daemon's own session limit at
/// its largest).
pub const SHOWN_SESSIONS_MAX: usize = 1024;
/// Most views of one session: the most clients one session can have at
/// the largest setting (64), and the attachments of other accounts, which
/// have a limit of their own (8).
pub const SHOWN_VIEWS_MAX: usize = 72;
/// Most views of one `SessionShown` over every session together (the
/// most clients a daemon can have at the largest setting, 256, and the
/// attachments of other accounts). Every list at these limits stays
/// within the 64 KiB control cap.
pub const SHOWN_VIEWS_TOTAL_MAX: usize = 320;
/// Most bytes of an activation token (`RaiseView.token`,
/// `RaiseAsked.token`).
pub const ACTIVATION_TOKEN_MAX: usize = 256;

/// One session and the views the daemon has of it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ShownSession {
    /// The session.
    pub session: SessionId,
    /// Its views, in the order of their client ids (at most
    /// [`SHOWN_VIEWS_MAX`]). A session nobody shows may be left out of the
    /// list or sent with no view.
    pub views: Vec<ShownView>,
}

/// One client's view of a session.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ShownView {
    /// The attachment's client id.
    pub client: ClientId,
    /// The kind of client: a window, the terminal client, a phone.
    pub kind: ClientKind,
    /// Who is behind it.
    pub who: RosterWho,
    /// The attachment's role.
    pub role: Role,
    /// Its connection is up; `false` while the daemon keeps its place for
    /// a resume.
    pub connected: bool,
    /// The process tag it sent in `ClientPlace`; `None` when it sent none,
    /// for a peer from another account, and for any view sent to such a
    /// peer.
    pub process: Option<[u8; PROCESS_TAG_LEN]>,
    /// The window number it sent in `ClientPlace`; `None` as `process`.
    pub window: Option<u64>,
    /// It said it can bring its window to the front when asked; `false`
    /// as `process` is `None`.
    pub raise: bool,
}

impl ShownView {
    /// The view without what only the owner's own clients see: its
    /// process, its window and whether it can be raised.
    pub fn strip(&mut self) {
        self.process = None;
        self.window = None;
        self.raise = false;
    }

    /// Whether the view keeps the rule for a peer from another account:
    /// such a view has no process, no window and no raise.
    #[must_use]
    pub fn guest_rule_kept(&self) -> bool {
        self.who != RosterWho::Account
            || (self.process.is_none() && self.window.is_none() && !self.raise)
    }
}

/// The list as a peer from another account is sent it: every view, the
/// owner's included, without its process, its window or a raise. The
/// daemon calls it for every `SessionShown` to such a peer.
pub fn strip_for_guest(sessions: &mut [ShownSession]) {
    for s in sessions {
        for v in &mut s.views {
            v.strip();
        }
    }
}

/// The list as any reader is sent it: the views of peers from other
/// accounts without their process, window or raise (what a guest's client
/// sends in `ClientPlace` is never passed on). The daemon calls it for
/// every `SessionShown`, and [`strip_for_guest`] on top for a guest reader.
pub fn strip_guest_views(sessions: &mut [ShownSession]) {
    for s in sessions {
        for v in &mut s.views {
            if v.who == RosterWho::Account {
                v.strip();
            }
        }
    }
}

/// Whether `t` may travel as an activation token: 1 to
/// [`ACTIVATION_TOKEN_MAX`] bytes of printable ASCII (space to `~`). What
/// it means is the desktop's business.
#[must_use]
pub fn activation_token_ok(t: &str) -> bool {
    !t.is_empty()
        && t.len() <= ACTIVATION_TOKEN_MAX
        && t.bytes().all(|b| (0x20..=0x7E).contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(who: RosterWho, n: u64) -> ShownView {
        ShownView {
            client: ClientId(n),
            kind: ClientKind::Gui,
            who,
            role: Role::ReadWrite,
            connected: true,
            process: Some([n as u8; PROCESS_TAG_LEN]),
            window: Some(n),
            raise: true,
        }
    }

    fn list() -> Vec<ShownSession> {
        vec![
            ShownSession {
                session: SessionId(1),
                views: vec![view(RosterWho::Owner, 1), view(RosterWho::Device, 2)],
            },
            ShownSession {
                session: SessionId(2),
                views: vec![view(RosterWho::Account, 3), view(RosterWho::Owner, 4)],
            },
        ]
    }

    /// Broken, this shows a peer from another account told which process
    /// and window of the owner shows a session, or allowed to raise one.
    #[test]
    fn a_guest_reader_gets_no_process_window_or_raise() {
        let mut l = list();
        strip_for_guest(&mut l);
        for s in &l {
            for v in &s.views {
                assert_eq!((v.process, v.window, v.raise), (None, None, false));
                assert!(v.guest_rule_kept());
            }
        }
        // Everything else stays.
        assert_eq!(l[1].views[0].client, ClientId(3));
        assert_eq!(l[1].views[0].who, RosterWho::Account);
        assert!(l[0].views[1].connected);
    }

    /// Broken, this shows what a guest's client claims about its process
    /// and window passed on to the owner's clients, or the owner's own
    /// views stripped for the owner.
    #[test]
    fn every_reader_gets_guest_views_stripped_and_the_rest_whole() {
        let mut l = list();
        assert!(!l[1].views[0].guest_rule_kept());
        strip_guest_views(&mut l);
        assert!(
            l.iter()
                .flat_map(|s| &s.views)
                .all(ShownView::guest_rule_kept)
        );
        assert_eq!(l[1].views[0].process, None);
        assert_eq!(l[1].views[1].process, Some([4; PROCESS_TAG_LEN]));
        assert_eq!(l[0].views[0].window, Some(1));
        assert!(l[0].views[1].raise);
    }

    /// Broken, this shows an activation token with a control character, a
    /// non-ASCII byte, nothing or more than 256 bytes taken.
    #[test]
    fn activation_tokens_are_short_printable_ascii() {
        assert!(activation_token_ok("_TIME1234"));
        assert!(activation_token_ok(&"t".repeat(ACTIVATION_TOKEN_MAX)));
        assert!(activation_token_ok("a b~"));
        assert!(!activation_token_ok(""));
        assert!(!activation_token_ok(&"t".repeat(ACTIVATION_TOKEN_MAX + 1)));
        assert!(!activation_token_ok("a\nb"));
        assert!(!activation_token_ok("a\x7f"));
        assert!(!activation_token_ok("é"));
    }
}
