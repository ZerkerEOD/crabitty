//! Rust shapes of the API 1.8 types the service RPC carries (the worlds
//! `plugin-ext8` and `service-ext8`: the interfaces `own-program` and `git`
//! of `crates/plugin-api/wit/service.wit`, for services only, and `ui3` of
//! `crates/plugin-api/wit/ui3.wit`). Field and case order follow the WIT
//! exactly; the encoding is [`crate::value`]; `WIRE.md` 5.11 lists the
//! functions.
//!
//! Nothing here changes the frames, the control channel or
//! [`crate::PROTOCOL_VERSION`]: a new function is a new name (WIRE.md 8).
//! A host older than API 1.8 answers each of them "unknown function"
//! ([`crate::status::is_unknown_function`]).

use crate::api::WitError;
use crate::call::Response;
use crate::client::PluginConn;
use crate::hosts::Placement;
use crate::value::{Reader, Value, ValueError, Writer};

/// Function names of API 1.8 (`<interface>.<function>`, as in the WIT).
pub mod names {
    /// `own-program.open` (plugin → host).
    pub const OPEN_OWN_PROGRAM: &str = "own-program.open";
    /// `git.pane-state` (plugin → host).
    pub const PANE_STATE: &str = "git.pane-state";
    /// `ui3.set-status-icon` (plugin → host).
    pub const SET_STATUS_ICON: &str = "ui3.set-status-icon";

    /// The API 1.8 functions a service may call (WIRE.md 5.11), in WIT
    /// order.
    pub const HOST: &[&str] = &[OPEN_OWN_PROGRAM, PANE_STATE, SET_STATUS_ICON];
}

/// `ui3.status-icon`: the icons of `ui2` in the same order, then `branch`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StatusIcon {
    /// `check`.
    Check,
    /// `cross`.
    Cross,
    /// `robot`.
    Robot,
    /// `shield`.
    Shield,
    /// `record`.
    Record,
    /// `plug`.
    Plug,
    /// `people`.
    People,
    /// `lock`.
    Lock,
    /// `alert`.
    Alert,
    /// `bell`.
    Bell,
    /// `search`.
    Search,
    /// `branch`.
    Branch,
}

impl StatusIcon {
    /// Every case, in WIT order (the index is the case's encoding).
    pub const ALL: [Self; 12] = [
        Self::Check,
        Self::Cross,
        Self::Robot,
        Self::Shield,
        Self::Record,
        Self::Plug,
        Self::People,
        Self::Lock,
        Self::Alert,
        Self::Bell,
        Self::Search,
        Self::Branch,
    ];

    /// The WIT name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Check => "check",
            Self::Cross => "cross",
            Self::Robot => "robot",
            Self::Shield => "shield",
            Self::Record => "record",
            Self::Plug => "plug",
            Self::People => "people",
            Self::Lock => "lock",
            Self::Alert => "alert",
            Self::Bell => "bell",
            Self::Search => "search",
            Self::Branch => "branch",
        }
    }

    fn index(self) -> u64 {
        Self::ALL.iter().position(|i| *i == self).unwrap_or(0) as u64
    }
}

impl Value for StatusIcon {
    fn encode(&self, w: &mut Vec<u8>) {
        w.uleb(self.index());
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        let i = r.case(Self::ALL.len() as u32)? as usize;
        Ok(Self::ALL[i])
    }
}

/// The values of [`RepositoryState::why_not`].
pub mod why_not {
    /// The repository has settings of its own that may run programs.
    pub const SETTINGS: &str = "settings";
    /// No git was found on this computer.
    pub const NO_GIT: &str = "no-git";
    /// git could not be run, ended with an error or said too much.
    pub const FAILED: &str = "failed";
    /// git did not answer in time.
    pub const TIMED_OUT: &str = "timed-out";
}

/// `git.repository-state`: facts about the repository a pane's folder
/// is in. Names in it (the branch, what it follows, the folder) come from
/// the repository: untrusted text, one line each.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RepositoryState {
    /// `root`: the top folder of the work tree.
    pub root: String,
    /// `branch`: `None` when no branch is checked out.
    pub branch: Option<String>,
    /// `commit`: 12 characters, only when no branch is checked out.
    pub commit: Option<String>,
    /// `follows`: the branch it follows (`origin/main`).
    pub follows: Option<String>,
    /// `ahead`: commits not pushed.
    pub ahead: Option<u32>,
    /// `behind`: commits behind, as of the last fetch.
    pub behind: Option<u32>,
    /// `staged`.
    pub staged: u32,
    /// `changed`.
    pub changed: u32,
    /// `untracked`.
    pub untracked: u32,
    /// `conflicts`.
    pub conflicts: u32,
    /// `stashes`.
    pub stashes: u32,
    /// `state-read`: whether git was asked. When false only `root`,
    /// `branch` and `commit` mean anything.
    pub state_read: bool,
    /// `why-not`: why the state was not read, one of [`why_not`].
    pub why_not: Option<String>,
}

impl Value for RepositoryState {
    fn encode(&self, w: &mut Vec<u8>) {
        self.root.encode(w);
        self.branch.encode(w);
        self.commit.encode(w);
        self.follows.encode(w);
        self.ahead.encode(w);
        self.behind.encode(w);
        self.staged.encode(w);
        self.changed.encode(w);
        self.untracked.encode(w);
        self.conflicts.encode(w);
        self.stashes.encode(w);
        self.state_read.encode(w);
        self.why_not.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            root: Value::decode(r)?,
            branch: Value::decode(r)?,
            commit: Value::decode(r)?,
            follows: Value::decode(r)?,
            ahead: Value::decode(r)?,
            behind: Value::decode(r)?,
            staged: Value::decode(r)?,
            changed: Value::decode(r)?,
            untracked: Value::decode(r)?,
            conflicts: Value::decode(r)?,
            stashes: Value::decode(r)?,
            state_read: Value::decode(r)?,
            why_not: Value::decode(r)?,
        })
    }
}

/// Arguments of `own-program.open`: arguments, folder, placement, window.
pub type OpenOwnProgramArgs = (Vec<String>, Option<String>, Placement, Option<u64>);
/// Result of `own-program.open`: the pane.
pub type OpenOwnProgramResult = Result<u64, WitError>;
/// Arguments of `git.pane-state`.
pub type PaneStateArgs = (u64,);
/// Result of `git.pane-state`: `Ok(None)` when the folder is in no
/// repository.
pub type PaneStateResult = Result<Option<RepositoryState>, WitError>;
/// Arguments of `ui3.set-status-icon`: item, window, icon, short text.
pub type SetStatusIconArgs = (String, Option<u64>, Option<StatusIcon>, Option<String>);
/// Result of `ui3.set-status-icon`.
pub type SetStatusIconResult = Result<(), WitError>;

impl PluginConn {
    /// `own-program.open`: starts the plugin's own program in a pane with
    /// `args` (never the program itself: the host finds it from the
    /// manifest). Capability: `pane.open:<the program's file name>`; only
    /// for plugins that come with the terminal.
    ///
    /// # Errors
    /// The host's answer (`denied`, `invalid` for a refused folder or
    /// argument, `limited`, `unsupported` in the session daemon, `other`
    /// with the window's reason), or [`WitError::Other`] when the call
    /// could not be made.
    pub fn open_own_program(
        &mut self,
        args: &[String],
        cwd: Option<&str>,
        placement: Placement,
        window: Option<u64>,
    ) -> Result<u64, WitError> {
        let args: OpenOwnProgramArgs = (args.to_vec(), cwd.map(str::to_owned), placement, window);
        self.typed(names::OPEN_OWN_PROGRAM, &args.to_bytes())
    }

    /// `git.pane-state`: the state of the repository the folder of `pane`
    /// is in; `Ok(None)` when it is in none. Capabilities:
    /// `process.spawn:git` and `terminal.info`.
    ///
    /// # Errors
    /// The host's answer (`denied`, `gone`, `limited`, `unsupported` when
    /// the folder is not known or not on this computer), or
    /// [`WitError::Other`] when the call could not be made.
    pub fn pane_state(&mut self, pane: u64) -> Result<Option<RepositoryState>, WitError> {
        self.typed(names::PANE_STATE, &(pane,).to_bytes())
    }

    /// `ui3.set-status-icon`: as [`Self::set_status_icon`], with the icon
    /// `branch` too. Capability: `ui.status`.
    ///
    /// # Errors
    /// As for [`Self::set_status_icon`].
    pub fn set_status_icon3(
        &mut self,
        item: &str,
        window: Option<u64>,
        icon: Option<StatusIcon>,
        short: Option<&str>,
    ) -> Result<(), WitError> {
        let args: SetStatusIconArgs = (item.to_owned(), window, icon, short.map(str::to_owned));
        self.typed(names::SET_STATUS_ICON, &args.to_bytes())
    }

    fn typed<T: Value>(&mut self, name: &str, args: &[u8]) -> Result<T, WitError> {
        let reply = self
            .call(name, args)
            .map(|(r, _)| r)
            .map_err(|e| e.to_string());
        result_of(name, reply)
    }
}

/// A call's result from its response: the channel's or the host's failure
/// to run it, and an answer that does not decode, become
/// [`WitError::Other`] naming the function.
fn result_of<T: Value>(name: &str, reply: Result<Response, String>) -> Result<T, WitError> {
    match reply {
        Ok(Response::Returned(b)) => match Result::<T, WitError>::from_bytes(&b) {
            Ok(r) => r,
            Err(e) => Err(WitError::Other(format!("{name}: {e}"))),
        },
        Ok(Response::Failed(m)) | Err(m) => Err(WitError::Other(format!("{name}: {m}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status;

    fn rt<T: Value + PartialEq + std::fmt::Debug>(v: T) {
        assert_eq!(T::from_bytes(&v.to_bytes()), Ok(v));
    }

    /// Broken, `branch` would not be the twelfth case, one of the eleven
    /// older icons would travel under another index than in `ui2`, or an
    /// index past the list would be read as some icon.
    #[test]
    fn the_icons_of_1_7_keep_their_places_and_branch_follows() {
        for (i, icon) in StatusIcon::ALL.into_iter().enumerate() {
            assert_eq!(icon.to_bytes(), vec![i as u8], "{icon:?}");
            rt(icon);
        }
        for (old, new) in status::StatusIcon::ALL.into_iter().zip(StatusIcon::ALL) {
            assert_eq!(old.as_str(), new.as_str());
        }
        assert_eq!(StatusIcon::ALL.len(), status::StatusIcon::ALL.len() + 1);
        assert_eq!(StatusIcon::from_bytes(&[11]), Ok(StatusIcon::Branch));
        assert!(StatusIcon::from_bytes(&[12]).is_err());
        assert!(SetStatusIconArgs::from_bytes(&[1, b'n', 0, 1, 12, 0]).is_err());
        rt::<SetStatusIconArgs>(("n".into(), Some(2), Some(StatusIcon::Branch), None));
    }

    /// Broken, a field of the record or an argument would travel out of
    /// the WIT's order (the ahead count read as the behind count).
    #[test]
    fn records_and_arguments_follow_the_wit() {
        let s = RepositoryState {
            root: "/r".into(),
            branch: Some("m".into()),
            commit: None,
            follows: Some("o".into()),
            ahead: Some(1),
            behind: Some(2),
            staged: 3,
            changed: 4,
            untracked: 5,
            conflicts: 6,
            stashes: 7,
            state_read: true,
            why_not: None,
        };
        assert_eq!(
            s.to_bytes(),
            vec![
                2, b'/', b'r', 1, 1, b'm', 0, 1, 1, b'o', 1, 1, 1, 2, 3, 4, 5, 6, 7, 1, 0
            ]
        );
        rt(s.clone());
        rt::<PaneStateResult>(Ok(Some(s)));
        rt::<PaneStateResult>(Ok(Some(RepositoryState {
            commit: Some("0123456789ab".into()),
            why_not: Some(why_not::SETTINGS.into()),
            ..RepositoryState::default()
        })));
        // No repository is an answer, two bytes, not an error.
        assert_eq!(PaneStateResult::Ok(None).to_bytes(), vec![0, 0]);
        rt::<PaneStateResult>(Err(WitError::Gone));
        let open: OpenOwnProgramArgs = (
            vec!["screen".into()],
            Some("/r".into()),
            Placement::SplitDown,
            Some(9),
        );
        assert_eq!(
            open.to_bytes(),
            vec![
                1, 6, b's', b'c', b'r', b'e', b'e', b'n', 1, 2, b'/', b'r', 2, 1, 9
            ]
        );
        rt(open);
        rt::<OpenOwnProgramResult>(Ok(7));
    }

    /// Broken, an older host's answer would not be recognisable, and a
    /// service could not go on without the call.
    #[test]
    fn an_older_hosts_answer_is_recognised() {
        for name in names::HOST {
            let e = result_of::<()>(
                name,
                Ok(Response::Failed(format!("unknown function {name}"))),
            )
            .unwrap_err();
            assert!(status::is_unknown_function(&e), "{e:?}");
        }
        assert_eq!(
            result_of::<u64>("x", Ok(Response::Returned(vec![0, 5]))),
            Ok(5)
        );
        assert!(result_of::<u64>("x", Ok(Response::Returned(vec![9]))).is_err());
        assert!(result_of::<u64>("x", Err("closed".into())).is_err());
    }
}
