//! Sessions: names and targets (spec 8.2), creation, kill, rename, dormant sessions in `ls` (spec 5.10).
//!
//! Owner: WP-DAEMON (spec 26.3).
//!
//! A session is one window's worth of tabs, splits and tray (spec 5.1),
//! held as a [`SessionLayout`], plus what the daemon adds: its id, name,
//! times, size policy and size, the revision of its layout document and
//! the clients attached. Dormant sessions (5.10) are WP-PERSIST's; `ls`
//! lists only live ones until that lands.

use std::collections::BTreeSet;

use hermitty_core::layout::PaneId as CorePane;
use hermitty_core::session_layout::{IdentityIds, SessionLayout, SessionSize};
use hermitty_session_proto::ids::{ClientId, SessionId};
use hermitty_session_proto::intent::SizePolicy;
use hermitty_session_proto::layout::{LayoutDoc, PaneFacts};
use hermitty_session_proto::msg::{SessionInfo, SessionTarget};

/// Longest session name (spec 8.2).
pub const NAME_MAX: usize = 64;

/// Checks a session name: 1 to 64 characters of `[A-Za-z0-9._-]`.
pub fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > NAME_MAX {
        return Err(format!("a session name has 1 to {NAME_MAX} characters"));
    }
    if let Some(c) = name
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')))
    {
        return Err(format!(
            "a session name may contain only letters, digits, '.', '_' and '-' (not {c:?})"
        ));
    }
    Ok(())
}

/// The lowest unused decimal name (`0`, `1`, …), as tmux picks one.
pub fn pick_name(used: &dyn Fn(&str) -> bool) -> String {
    (0u64..)
        .map(|n| n.to_string())
        .find(|n| !used(n))
        .unwrap_or_default()
}

/// Why a target named no session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TargetError {
    /// No session matches (or there are none, for the most recent).
    NotFound,
    /// The prefix matches several sessions (their names, sorted).
    Ambiguous(Vec<String>),
}

impl TargetError {
    /// The message for the client.
    #[must_use]
    pub fn message(&self, target: &SessionTarget) -> String {
        match (self, target) {
            (Self::NotFound, SessionTarget::MostRecent) => "there are no sessions".into(),
            (Self::NotFound, SessionTarget::Name(n)) => format!("no session named {n:?}"),
            (Self::NotFound, SessionTarget::Id(i)) => format!("no session with id {i}"),
            (Self::Ambiguous(names), _) => {
                format!("several sessions match: {}", names.join(", "))
            }
        }
    }
}

/// One candidate for [`resolve`]: id, name and its recency (larger is more
/// recently attached or created).
#[derive(Clone, Copy, Debug)]
pub struct Candidate<'a> {
    /// Id.
    pub id: SessionId,
    /// Name.
    pub name: &'a str,
    /// Recency.
    pub recent: u64,
}

/// Resolves a target (spec 8.2): the exact name, else the unique name with
/// that prefix, else an error listing the candidates; `MostRecent` is the
/// most recently used session.
pub fn resolve(all: &[Candidate<'_>], target: &SessionTarget) -> Result<SessionId, TargetError> {
    match target {
        SessionTarget::MostRecent => all
            .iter()
            .max_by_key(|c| (c.recent, c.id))
            .map(|c| c.id)
            .ok_or(TargetError::NotFound),
        SessionTarget::Id(id) => all
            .iter()
            .find(|c| c.id == *id)
            .map(|c| c.id)
            .ok_or(TargetError::NotFound),
        SessionTarget::Name(n) => {
            if let Some(c) = all.iter().find(|c| c.name == n) {
                return Ok(c.id);
            }
            let mut hits: Vec<&Candidate<'_>> = all
                .iter()
                .filter(|c| c.name.starts_with(n.as_str()))
                .collect();
            match hits.len() {
                0 => Err(TargetError::NotFound),
                1 => Ok(hits[0].id),
                _ => {
                    hits.sort_by(|a, b| a.name.cmp(b.name));
                    Err(TargetError::Ambiguous(
                        hits.iter().map(|c| c.name.to_owned()).collect(),
                    ))
                }
            }
        }
    }
}

/// A live session.
#[derive(Debug)]
pub struct Session {
    /// Id (a `core::layout::WindowId` value, spec 3.4).
    pub id: SessionId,
    /// Name (spec 8.2).
    pub name: String,
    /// Created (daemon wall clock, ms).
    pub created_ms: u64,
    /// Last attach or detach (ms).
    pub last_attached_ms: Option<u64>,
    /// Recency for `MostRecent` (a daemon-wide counter).
    pub recent: u64,
    /// Tabs, splits, tray, markers.
    pub layout: SessionLayout,
    /// Size policy (spec 5.4).
    pub policy: SizePolicy,
    /// Current session size and engine cell size.
    pub size: SessionSize,
    /// Revision of the last document broadcast.
    pub rev: u64,
    /// Clients attached (connected or within their resume grace).
    pub clients: BTreeSet<ClientId>,
}

impl Session {
    /// `ls`'s entry. `connected` counts the attached clients with a live
    /// connection.
    #[must_use]
    pub fn info(&self, connected: usize) -> SessionInfo {
        SessionInfo {
            id: self.id,
            name: self.name.clone(),
            tabs: u32::try_from(self.layout.tabs().len()).unwrap_or(u32::MAX),
            panes: u32::try_from(self.layout.pane_ids().len()).unwrap_or(u32::MAX),
            cols: self.size.cols,
            rows: self.size.rows,
            policy: self.policy,
            clients: u32::try_from(connected).unwrap_or(u32::MAX),
            created_ms: self.created_ms,
            last_attached_ms: self.last_attached_ms,
            dormant: false,
            tmux: false,
        }
    }

    /// The layout document at the current revision.
    #[must_use]
    pub fn doc(&self, now_ms: u64, facts: &dyn Fn(CorePane) -> PaneFacts) -> LayoutDoc {
        let mut d = self.layout.to_doc(&IdentityIds, facts);
        d.rev = self.rev;
        d.daemon_now_ms = now_ms;
        d.session = self.id;
        d.name.clone_from(&self.name);
        d.cols = self.size.cols;
        d.rows = self.size.rows;
        d.policy = self.policy;
        d
    }

    /// The candidate of this session for [`resolve`].
    #[must_use]
    pub fn candidate(&self) -> Candidate<'_> {
        Candidate {
            id: self.id,
            name: &self.name,
            recent: self.recent,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        for ok in ["0", "work", "a.b_c-D9", &"x".repeat(64)] {
            assert_eq!(validate_name(ok), Ok(()), "{ok}");
        }
        for bad in ["", "a b", "é", "a/b", "a:b", &"x".repeat(65), "tab\t", "$x"] {
            assert!(validate_name(bad).is_err(), "{bad:?}");
        }
        let used = ["0", "1", "3"];
        assert_eq!(pick_name(&|n| used.contains(&n)), "2");
        assert_eq!(pick_name(&|_| false), "0");
    }

    fn c(id: u64, name: &'static str, recent: u64) -> Candidate<'static> {
        Candidate {
            id: SessionId(id),
            name,
            recent,
        }
    }

    #[test]
    fn targets() {
        let all = [
            c(1, "work", 5),
            c(2, "workshop", 9),
            c(3, "play", 7),
            c(4, "x", 1),
        ];
        let name = |n: &str| SessionTarget::Name(n.into());
        // Exact beats prefix.
        assert_eq!(resolve(&all, &name("work")), Ok(SessionId(1)));
        // A unique prefix.
        assert_eq!(resolve(&all, &name("pl")), Ok(SessionId(3)));
        assert_eq!(resolve(&all, &name("works")), Ok(SessionId(2)));
        // Several: the candidates, sorted.
        assert_eq!(
            resolve(&all, &name("wo")),
            Err(TargetError::Ambiguous(vec![
                "work".into(),
                "workshop".into()
            ]))
        );
        assert!(
            TargetError::Ambiguous(vec!["work".into(), "workshop".into()])
                .message(&name("wo"))
                .contains("work, workshop")
        );
        assert_eq!(resolve(&all, &name("zz")), Err(TargetError::NotFound));
        assert_eq!(resolve(&all, &SessionTarget::MostRecent), Ok(SessionId(2)));
        assert_eq!(
            resolve(&all, &SessionTarget::Id(SessionId(4))),
            Ok(SessionId(4))
        );
        assert_eq!(
            resolve(&all, &SessionTarget::Id(SessionId(9))),
            Err(TargetError::NotFound)
        );
        assert_eq!(
            resolve(&[], &SessionTarget::MostRecent),
            Err(TargetError::NotFound)
        );
    }
}
