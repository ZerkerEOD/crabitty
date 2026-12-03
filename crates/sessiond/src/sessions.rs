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

use crabitty_core::layout::PaneId as CorePane;
use crabitty_core::session_layout::{IdentityIds, SessionLayout, SessionSize};
use crabitty_session_proto::automation::PaneOnExit;
use crabitty_session_proto::ids::{ClientId, SessionId};
use crabitty_session_proto::intent::SizePolicy;
use crabitty_session_proto::layout::{LayoutDoc, PaneFacts};
use crabitty_session_proto::msg::{SessionInfo, SessionTarget};
use crabitty_session_transport::Scope;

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

/// Whether a peer with this scope may see and attach to a session.
/// Every session is inside [`Scope::All`]. A list of names holds a session
/// only by its whole name, and never a dormant session or one that mirrors
/// a tmux server: those are the owner's alone, whatever the list says.
#[must_use]
pub fn in_scope(scope: &Scope, name: &str, dormant: bool, tmux: bool) -> bool {
    match scope {
        Scope::All => true,
        Scope::Sessions(_) => !dormant && !tmux && scope.names(name),
    }
}

/// The one answer a shared peer gets for a session it may not see and for
/// a session that does not exist: the two must not differ in a byte.
pub const NO_SUCH_SESSION: &str = "no such session";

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
            (Self::NotFound, SessionTarget::Name(n)) => match n.strip_prefix('$') {
                Some(id) => format!("no session with id {id}"),
                None => format!("no session named {:?}", n.trim_start_matches('=')),
            },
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
/// most recently used session. A name may also be written `=NAME` (that
/// name exactly, never a prefix) or `$ID` (the session's id): neither `=`
/// nor `$` is allowed in a session name ([`validate_name`]), so the two
/// forms never stand for a name.
pub fn resolve(all: &[Candidate<'_>], target: &SessionTarget) -> Result<SessionId, TargetError> {
    if let SessionTarget::Name(n) = target {
        if let Some(exact) = n.strip_prefix('=') {
            return all
                .iter()
                .find(|c| c.name == exact)
                .map(|c| c.id)
                .ok_or(TargetError::NotFound);
        }
        if let Some(id) = n.strip_prefix('$').and_then(id_text) {
            return resolve(all, &SessionTarget::Id(SessionId(id)));
        }
    }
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

/// The digits of a `$ID` target: a decimal without sign or leading zero.
fn id_text(s: &str) -> Option<u64> {
    if s.is_empty() || s.len() > 20 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if s.len() > 1 && s.starts_with('0') {
        return None;
    }
    s.parse().ok()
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
    /// Activity known apart from the panes' clocks (ms): the creation, or
    /// what the daemon before a live upgrade reported (`None`: it did not
    /// know).
    pub active_ms: Option<u64>,
    /// Pane activity at or before this instant ([`crate::panes::mono_ms`])
    /// does not count: the panes were taken over by a live upgrade.
    pub pane_floor_ms: u64,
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
    /// What the session's panes do when their program ends, before the
    /// service-wide `shell.on_exit` (`None`: that setting). Set when the
    /// session is started for a program that drives sessions, kept in its
    /// layout file.
    pub on_exit: Option<PaneOnExit>,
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
            last_active_ms: None,
            running: false,
        }
    }

    /// The last activity (wall clock ms): the latest of the known times
    /// and of the panes' last activity (`panes`, in
    /// [`crate::panes::mono_ms`], turned into wall clock time against
    /// `now_ms` and `now_mono`). `None` when nothing is known.
    #[must_use]
    pub fn last_active_ms(
        &self,
        panes: impl IntoIterator<Item = u64>,
        now_ms: u64,
        now_mono: u64,
    ) -> Option<u64> {
        let pane = panes
            .into_iter()
            .filter(|&m| m > self.pane_floor_ms)
            .max()
            .map(|m| now_ms.saturating_sub(now_mono.saturating_sub(m)));
        [self.active_ms, self.last_attached_ms, pane]
            .into_iter()
            .flatten()
            .max()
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

    #[test]
    fn exact_and_id_forms_of_a_name() {
        let all = [c(1, "work", 5), c(2, "workshop", 9), c(13, "play", 7)];
        let name = |n: &str| SessionTarget::Name(n.into());
        // `=NAME` is that name only, never a prefix.
        assert_eq!(resolve(&all, &name("=work")), Ok(SessionId(1)));
        assert_eq!(resolve(&all, &name("=pl")), Err(TargetError::NotFound));
        assert_eq!(resolve(&all, &name("=")), Err(TargetError::NotFound));
        // `$ID` is the id.
        assert_eq!(resolve(&all, &name("$13")), Ok(SessionId(13)));
        assert_eq!(resolve(&all, &name("$3")), Err(TargetError::NotFound));
        // Not an id: no session has such a name either.
        for bad in ["$", "$x", "$013", "$-1", "$1 "] {
            assert_eq!(
                resolve(&all, &name(bad)),
                Err(TargetError::NotFound),
                "{bad}"
            );
        }
        // The messages name what was asked.
        assert_eq!(
            TargetError::NotFound.message(&name("$3")),
            "no session with id 3"
        );
        assert_eq!(
            TargetError::NotFound.message(&name("=pl")),
            "no session named \"pl\""
        );
        // Neither character is legal in a name.
        assert!(validate_name("=work").is_err());
        assert!(validate_name("$1").is_err());
    }

    fn session(active_ms: Option<u64>, last_attached_ms: Option<u64>, floor: u64) -> Session {
        let (layout, _) = SessionLayout::start(Default::default(), 80, 24);
        Session {
            id: SessionId(1),
            name: "s".into(),
            created_ms: 1_000,
            last_attached_ms,
            active_ms,
            pane_floor_ms: floor,
            recent: 0,
            layout,
            policy: SizePolicy::Smallest,
            size: crate::sizing::DEFAULT_SIZE,
            rev: 0,
            clients: BTreeSet::new(),
            on_exit: None,
        }
    }

    #[test]
    fn the_last_activity_is_the_latest_known_time() {
        // Wall clock 100 000 at monotonic 50 000: a pane active at
        // monotonic 49 000 was active at 99 000.
        let s = session(Some(1_000), Some(5_000), 0);
        assert_eq!(
            s.last_active_ms([49_000, 10], 100_000, 50_000),
            Some(99_000)
        );
        assert_eq!(s.last_active_ms([], 100_000, 50_000), Some(5_000));
        let s = session(Some(1_000), None, 0);
        assert_eq!(s.last_active_ms([], 100_000, 50_000), Some(1_000));
        // Taken over by a live upgrade: the panes count after the floor
        // only, and with no time reported nothing is known.
        let s = session(Some(7_000), None, 49_500);
        assert_eq!(s.last_active_ms([49_000], 100_000, 50_000), Some(7_000));
        assert_eq!(s.last_active_ms([49_800], 100_000, 50_000), Some(99_800));
        let s = session(None, None, 49_500);
        assert_eq!(s.last_active_ms([49_500], 100_000, 50_000), None);
        assert_eq!(s.last_active_ms([49_501], 100_000, 50_000), Some(99_501));
    }

    #[test]
    fn scopes() {
        let all = Scope::All;
        for (dormant, tmux) in [(false, false), (true, false), (false, true), (true, true)] {
            assert!(in_scope(&all, "work", dormant, tmux));
        }
        let listed = Scope::Sessions(vec!["work".into(), "demo".into()]);
        assert!(in_scope(&listed, "work", false, false));
        assert!(in_scope(&listed, "demo", false, false));
        // A whole name, never a prefix, a longer name or another case.
        for other in ["wor", "workshop", "Work", "", "play"] {
            assert!(!in_scope(&listed, other, false, false), "{other:?}");
        }
        // Dormant sessions and tmux mirrors stay the owner's.
        assert!(!in_scope(&listed, "work", true, false));
        assert!(!in_scope(&listed, "work", false, true));
        assert!(!in_scope(&listed, "work", true, true));
        // An empty list holds nothing.
        assert!(!in_scope(
            &Scope::Sessions(Vec::new()),
            "work",
            false,
            false
        ));
    }
}
