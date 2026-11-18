//! The permission broker (remote-sessions spec 17.4), as decisions over
//! plain values so every rule has a test:
//!
//! - a `PermissionRequest` is held only when it comes from a **verified**
//!   pane (the daemon placed the caller below the pane's shell) and at
//!   least one client that **may decide** watches that agent session
//!   (read-write and an admin peer, mobile spec 9; the caller counts
//!   them); otherwise the hook answers "no decision" at once and the agent
//!   asks in its own terminal;
//! - the first answer from a client that may decide wins; a read-only
//!   client's answer is dropped (and logged), one from a read-write client
//!   that is not an admin is refused by the caller before it gets here;
//! - the timeout or the last watcher that may decide leaving ends the
//!   request with "no decision";
//! - nothing is ever allowed without a person's answer (no rule, no
//!   default, no demo path produces `allow`).
//!
//! The caller turns [`Release`] into `hooks.release` and [`Reply`] into
//! `hooks.reply`, logs every outcome and raises `/permission-decided`.

use std::collections::BTreeMap;

pub use crate::schema::Outcome;

/// A held request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pending {
    /// The host's hook call id.
    pub call_id: u64,
    /// The agent session (its key in the registry).
    pub agent_session: String,
    /// Tool name (sanitised).
    pub tool: String,
    /// What the tool would do (sanitised).
    pub input_summary: String,
    /// When it ends without an answer (ms since the epoch).
    pub deadline_ms: u64,
}

/// What to do with a new request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Admit {
    /// Hold it (answer the hook `pending`) under this permission id.
    Hold(u64),
    /// Answer the hook "no decision" now.
    NoDecision(Outcome),
}

/// An answer to send back through `hooks.reply`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reply {
    /// Permission id.
    pub id: u64,
    /// The hook call.
    pub call_id: u64,
    /// Allow or deny.
    pub outcome: Outcome,
    /// The request as it was held.
    pub pending: Pending,
}

/// A request ended without an answer (`hooks.release`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    /// Permission id.
    pub id: u64,
    /// Why.
    pub outcome: Outcome,
    /// The request as it was held.
    pub pending: Pending,
}

/// What became of an answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answered {
    /// It decided the request.
    Decided(Reply),
    /// From a read-only client: dropped.
    ReadOnly,
    /// No such request (already decided, timed out or never held).
    Unknown,
}

/// Held requests.
#[derive(Clone, Debug, Default)]
pub struct Broker {
    pending: BTreeMap<u64, Pending>,
    next: u64,
}

/// Requests held at most at once (the host allows 16 pending hook calls
/// per plugin; this keeps the broker's own state bounded the same way).
pub const MAX_HELD: usize = 16;

impl Broker {
    /// Decides whether to hold a request. `rw_watchers` is the number of
    /// clients watching `agent_session` that may decide (read-write admin
    /// peers); `timeout_ms` the
    /// configured `permission_timeout`.
    #[allow(clippy::too_many_arguments)]
    pub fn request(
        &mut self,
        now_ms: u64,
        call_id: u64,
        verified: bool,
        rw_watchers: usize,
        agent_session: &str,
        tool: &str,
        input_summary: &str,
        timeout_ms: u64,
    ) -> Admit {
        if !verified {
            return Admit::NoDecision(Outcome::Unverified);
        }
        if rw_watchers == 0 || self.pending.len() >= MAX_HELD {
            return Admit::NoDecision(Outcome::NoWatcher);
        }
        self.next += 1;
        let id = self.next;
        self.pending.insert(
            id,
            Pending {
                call_id,
                agent_session: agent_session.to_owned(),
                tool: tool.to_owned(),
                input_summary: input_summary.to_owned(),
                deadline_ms: now_ms.saturating_add(timeout_ms),
            },
        );
        Admit::Hold(id)
    }

    /// An answer from a client of role `read_write`.
    pub fn answer(&mut self, id: u64, read_write: bool, allow: bool) -> Answered {
        if !self.pending.contains_key(&id) {
            return Answered::Unknown;
        }
        if !read_write {
            return Answered::ReadOnly;
        }
        let pending = self.pending.remove(&id).expect("checked");
        Answered::Decided(Reply {
            id,
            call_id: pending.call_id,
            outcome: if allow { Outcome::Allow } else { Outcome::Deny },
            pending,
        })
    }

    /// Requests whose deadline passed.
    pub fn expire(&mut self, now_ms: u64) -> Vec<Release> {
        let due: Vec<u64> = self
            .pending
            .iter()
            .filter(|(_, p)| p.deadline_ms <= now_ms)
            .map(|(id, _)| *id)
            .collect();
        due.into_iter()
            .filter_map(|id| {
                self.pending.remove(&id).map(|pending| Release {
                    id,
                    outcome: Outcome::Timeout,
                    pending,
                })
            })
            .collect()
    }

    /// The watchers of `agent_session` changed; with no watcher that may
    /// decide left (`rw_watchers`) its requests end.
    pub fn watchers_changed(&mut self, agent_session: &str, rw_watchers: usize) -> Vec<Release> {
        if rw_watchers > 0 {
            return Vec::new();
        }
        let ids: Vec<u64> = self
            .pending
            .iter()
            .filter(|(_, p)| p.agent_session == agent_session)
            .map(|(id, _)| *id)
            .collect();
        ids.into_iter()
            .filter_map(|id| {
                self.pending.remove(&id).map(|pending| Release {
                    id,
                    outcome: Outcome::NoWatcher,
                    pending,
                })
            })
            .collect()
    }

    /// Ends every request (the plugin stops): the host answers them "no
    /// decision" too, this keeps the log right.
    pub fn release_all(&mut self) -> Vec<Release> {
        std::mem::take(&mut self.pending)
            .into_iter()
            .map(|(id, pending)| Release {
                id,
                outcome: Outcome::NoWatcher,
                pending,
            })
            .collect()
    }

    /// Held requests, oldest first.
    pub fn pending(&self) -> impl Iterator<Item = (u64, &Pending)> {
        self.pending.iter().map(|(k, v)| (*k, v))
    }

    /// Held requests of one agent session.
    pub fn count_for(&self, agent_session: &str) -> usize {
        self.pending
            .values()
            .filter(|p| p.agent_session == agent_session)
            .count()
    }

    /// The earliest deadline, if any request is held.
    pub fn next_deadline(&self) -> Option<u64> {
        self.pending.values().map(|p| p.deadline_ms).min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn held(b: &mut Broker, call: u64, rw: usize) -> Admit {
        b.request(1_000, call, true, rw, "claude:s", "Bash", "ls", 120_000)
    }

    #[test]
    fn unverified_or_unwatched_is_no_decision_at_once() {
        let mut b = Broker::default();
        assert_eq!(
            b.request(0, 1, false, 3, "claude:s", "Bash", "ls", 1),
            Admit::NoDecision(Outcome::Unverified)
        );
        assert_eq!(held(&mut b, 2, 0), Admit::NoDecision(Outcome::NoWatcher));
        assert_eq!(b.pending().count(), 0);
    }

    #[test]
    fn first_read_write_answer_wins_and_read_only_is_dropped() {
        let mut b = Broker::default();
        let Admit::Hold(id) = held(&mut b, 7, 1) else {
            panic!()
        };
        assert_eq!(b.answer(id, false, true), Answered::ReadOnly);
        assert_eq!(b.pending().count(), 1, "a read-only answer changes nothing");
        let Answered::Decided(r) = b.answer(id, true, false) else {
            panic!()
        };
        assert_eq!((r.call_id, r.outcome), (7, Outcome::Deny));
        assert_eq!(b.answer(id, true, true), Answered::Unknown, "second answer");
        let Admit::Hold(id) = held(&mut b, 8, 2) else {
            panic!()
        };
        let Answered::Decided(r) = b.answer(id, true, true) else {
            panic!()
        };
        assert_eq!(r.outcome, Outcome::Allow);
    }

    #[test]
    fn timeout_and_last_watcher_leaving_release() {
        let mut b = Broker::default();
        let Admit::Hold(a) = held(&mut b, 1, 1) else {
            panic!()
        };
        assert!(b.expire(120_999).is_empty());
        assert_eq!(b.next_deadline(), Some(121_000));
        let r = b.expire(121_000);
        assert_eq!((r[0].id, r[0].outcome), (a, Outcome::Timeout));
        let Admit::Hold(c) = held(&mut b, 2, 1) else {
            panic!()
        };
        assert!(b.watchers_changed("claude:s", 1).is_empty());
        assert!(b.watchers_changed("claude:other", 0).is_empty());
        let r = b.watchers_changed("claude:s", 0);
        assert_eq!((r[0].id, r[0].outcome), (c, Outcome::NoWatcher));
        assert_eq!(b.answer(c, true, true), Answered::Unknown);
    }

    #[test]
    fn bounded() {
        let mut b = Broker::default();
        for i in 0..MAX_HELD as u64 {
            assert!(matches!(held(&mut b, i, 1), Admit::Hold(_)));
        }
        assert_eq!(held(&mut b, 99, 1), Admit::NoDecision(Outcome::NoWatcher));
        assert_eq!(b.release_all().len(), MAX_HELD);
    }

    #[test]
    fn no_path_allows_without_an_answer() {
        // Every way a request can end other than a read-write answer is
        // "no decision".
        let mut b = Broker::default();
        for _ in 0..4 {
            held(&mut b, 1, 1);
        }
        let mut ends: Vec<Outcome> = b.expire(u64::MAX).into_iter().map(|r| r.outcome).collect();
        held(&mut b, 1, 1);
        ends.extend(
            b.watchers_changed("claude:s", 0)
                .into_iter()
                .map(|r| r.outcome),
        );
        held(&mut b, 1, 1);
        ends.extend(b.release_all().into_iter().map(|r| r.outcome));
        assert!(
            ends.iter()
                .all(|o| !matches!(o, Outcome::Allow | Outcome::Deny))
        );
    }
}
