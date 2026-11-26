//! The parts of asking a person to allow a write that are only numbers:
//! the line of requests of each session, who may answer the one that is
//! shown, how long a request may wait, and the pause after denials.
//!
//! Nothing here touches a connection, a pane or the bytes of a write. The
//! actor (`actor/control/write.rs`) keeps the bytes beside the call that
//! waits and asks this table what to do. An answer counts here only from
//! the connection the request was shown to, only once, and only while the
//! request is still open: a request leaves the table the moment it is
//! decided, whatever decided it.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use crabitty_session_proto::control::ApprovalChoice;

/// How long a write waits for a person's answer at most, counted from the
/// moment it asked (waiting behind other requests included).
pub const APPROVAL_WAIT: Duration = Duration::from_secs(60);
/// Requests of one session that may wait behind the one that is shown.
pub const WAITING_MAX: usize = 4;
/// Denials in a row after which a control attachment is paused.
pub const DENIALS_BEFORE_PAUSE: u32 = 3;
/// The first pause; each later one is twice as long.
pub const PAUSE_FIRST: Duration = Duration::from_secs(30);
/// The longest pause.
pub const PAUSE_MAX: Duration = Duration::from_secs(600);

/// What a person's answer decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// This one write.
    Once,
    /// This write and the later ones of the same caller to the same pane.
    Session,
    /// No.
    Deny,
}

/// The verdict of `choice` for a request that may (`may_grant`) or may not
/// offer "Allow for this session": without the offer that answer is read
/// as a denial.
#[must_use]
pub const fn verdict(choice: ApprovalChoice, may_grant: bool) -> Verdict {
    match choice {
        ApprovalChoice::Once => Verdict::Once,
        ApprovalChoice::Session if may_grant => Verdict::Session,
        ApprovalChoice::Session | ApprovalChoice::Deny => Verdict::Deny,
    }
}

/// Why a request was not taken in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Full {
    /// One is shown and [`WAITING_MAX`] wait in this session already.
    Session,
}

/// Where a request stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    /// Waiting behind the one that is shown.
    Waiting,
    /// Shown to connection `conn`, client `client`.
    Shown {
        /// The approver's connection.
        conn: u64,
        /// The approver's client id.
        client: u64,
    },
}

#[derive(Clone, Debug)]
struct Req<K> {
    session: u64,
    key: K,
    until: Instant,
    may_grant: bool,
    place: Place,
}

/// A request that left the table without an answer that counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gone<K> {
    /// Its id.
    pub id: u64,
    /// The caller's key.
    pub key: K,
    /// Where it stood: whom to tell that it is closed.
    pub place: Place,
}

/// An answer that counted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decided<K> {
    /// The request's id.
    pub id: u64,
    /// The caller's key.
    pub key: K,
    /// What the person decided.
    pub verdict: Verdict,
    /// The client that decided.
    pub client: u64,
}

/// The requests of every session: at most one shown per session (and so
/// at most one per approver's connection, which is attached to one
/// session), at most [`WAITING_MAX`] behind it.
#[derive(Debug)]
pub struct Asks<K> {
    next: u64,
    reqs: BTreeMap<u64, Req<K>>,
    lines: BTreeMap<u64, VecDeque<u64>>,
}

impl<K> Default for Asks<K> {
    fn default() -> Self {
        Self {
            next: 1,
            reqs: BTreeMap::new(),
            lines: BTreeMap::new(),
        }
    }
}

impl<K: Copy + PartialEq> Asks<K> {
    /// Takes a request of `session` in, to be shown when its turn comes,
    /// answered by `until` at the latest: its id.
    ///
    /// # Errors
    /// [`Full::Session`] when the session has one shown and
    /// [`WAITING_MAX`] waiting.
    pub fn push(
        &mut self,
        session: u64,
        key: K,
        until: Instant,
        may_grant: bool,
    ) -> Result<u64, Full> {
        let line = self.lines.entry(session).or_default();
        if line.len() > WAITING_MAX {
            return Err(Full::Session);
        }
        let id = self.next;
        self.next = self.next.wrapping_add(1).max(1);
        line.push_back(id);
        self.reqs.insert(
            id,
            Req {
                session,
                key,
                until,
                may_grant,
                place: Place::Waiting,
            },
        );
        Ok(id)
    }

    /// The request of `session` to show now: the first of its line when
    /// none is shown.
    #[must_use]
    pub fn next_to_show(&self, session: u64) -> Option<(u64, K)> {
        let first = *self.lines.get(&session)?.front()?;
        let r = self.reqs.get(&first)?;
        (r.place == Place::Waiting).then_some((first, r.key))
    }

    /// Request `id` is shown to `conn` (client `client`): only an answer
    /// from there counts. `false` when it is not the next to show.
    pub fn show(&mut self, id: u64, conn: u64, client: u64) -> bool {
        let Some(r) = self.reqs.get(&id) else {
            return false;
        };
        if self.next_to_show(r.session).map(|(i, _)| i) != Some(id) {
            return false;
        }
        if let Some(r) = self.reqs.get_mut(&id) {
            r.place = Place::Shown { conn, client };
        }
        true
    }

    /// Whether request `id` offers "Allow for this session".
    #[must_use]
    pub fn may_grant(&self, id: u64) -> bool {
        self.reqs.get(&id).is_some_and(|r| r.may_grant)
    }

    /// When request `id` stops waiting.
    #[must_use]
    pub fn until(&self, id: u64) -> Option<Instant> {
        self.reqs.get(&id).map(|r| r.until)
    }

    /// A person's answer from connection `conn`. It counts only for the
    /// shown request `id` and only from the connection it was shown to;
    /// anything else changes nothing and gives `None`. A counted answer
    /// takes the request out.
    pub fn answer(&mut self, conn: u64, id: u64, choice: ApprovalChoice) -> Option<Decided<K>> {
        let r = self.reqs.get(&id)?;
        let Place::Shown { conn: to, client } = r.place else {
            return None;
        };
        if to != conn {
            return None;
        }
        let verdict = verdict(choice, r.may_grant);
        let key = r.key;
        self.take(id);
        Some(Decided {
            id,
            key,
            verdict,
            client,
        })
    }

    fn take(&mut self, id: u64) -> Option<Req<K>> {
        let r = self.reqs.remove(&id)?;
        if let Some(line) = self.lines.get_mut(&r.session) {
            line.retain(|i| *i != id);
            if line.is_empty() {
                self.lines.remove(&r.session);
            }
        }
        Some(r)
    }

    /// Takes out every request for which `f` holds, oldest first.
    pub fn remove_where(&mut self, f: impl Fn(u64, &K, Place) -> bool) -> Vec<Gone<K>> {
        let ids: Vec<u64> = self
            .reqs
            .iter()
            .filter(|(id, r)| f(**id, &r.key, r.place))
            .map(|(id, _)| *id)
            .collect();
        ids.into_iter()
            .filter_map(|id| {
                self.take(id).map(|r| Gone {
                    id,
                    key: r.key,
                    place: r.place,
                })
            })
            .collect()
    }

    /// Takes out the request of `key`.
    pub fn remove_key(&mut self, key: K) -> Option<Gone<K>> {
        self.remove_where(|_, k, _| *k == key).into_iter().next()
    }

    /// Takes out the requests whose time is up at `now`.
    pub fn due(&mut self, now: Instant) -> Vec<Gone<K>> {
        let late: Vec<u64> = self
            .reqs
            .iter()
            .filter(|(_, r)| r.until <= now)
            .map(|(id, _)| *id)
            .collect();
        late.into_iter()
            .filter_map(|id| {
                self.take(id).map(|r| Gone {
                    id,
                    key: r.key,
                    place: r.place,
                })
            })
            .collect()
    }

    /// Takes out the shown requests for which `still_there(conn, client)`
    /// no longer holds: their approver went away or may no longer answer.
    pub fn approvers_lost(&mut self, still_there: impl Fn(u64, u64) -> bool) -> Vec<Gone<K>> {
        self.remove_where(|_, _, place| match place {
            Place::Shown { conn, client } => !still_there(conn, client),
            Place::Waiting => false,
        })
    }

    /// The earliest time a request stops waiting.
    #[must_use]
    pub fn deadline(&self) -> Option<Instant> {
        self.reqs.values().map(|r| r.until).min()
    }

    /// The sessions with a request waiting to be shown.
    #[must_use]
    pub fn sessions_waiting(&self) -> Vec<u64> {
        self.lines
            .iter()
            .filter(|(_, line)| {
                line.front()
                    .and_then(|id| self.reqs.get(id))
                    .is_some_and(|r| r.place == Place::Waiting)
            })
            .map(|(s, _)| *s)
            .collect()
    }

    /// Whether connection `conn` is shown a request now.
    #[must_use]
    pub fn shows_to(&self, conn: u64) -> bool {
        self.reqs
            .values()
            .any(|r| matches!(r.place, Place::Shown { conn: c, .. } if c == conn))
    }

    /// How many requests there are.
    #[must_use]
    pub fn len(&self) -> usize {
        self.reqs.len()
    }

    /// No request waits.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.reqs.is_empty()
    }

    /// Every session's line holds at most one shown request, at its front,
    /// and at most [`WAITING_MAX`] behind it; every request is in its line.
    #[must_use]
    pub fn well_formed(&self) -> bool {
        let in_lines: usize = self.lines.values().map(VecDeque::len).sum();
        in_lines == self.reqs.len()
            && self.lines.iter().all(|(s, line)| {
                line.len() <= WAITING_MAX + 1
                    && line.iter().enumerate().all(|(i, id)| {
                        self.reqs.get(id).is_some_and(|r| {
                            r.session == *s && (i == 0 || r.place == Place::Waiting)
                        })
                    })
            })
    }
}

/// The pause of one control attachment after denials in a row: after
/// [`DENIALS_BEFORE_PAUSE`] of them its requests are refused for
/// [`PAUSE_FIRST`], and each denial after that pauses it again for twice
/// as long as the last time, up to [`PAUSE_MAX`]. An allowed write starts
/// the count again.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tired {
    denials: u32,
    next: Option<Duration>,
    until: Option<Instant>,
}

impl Tired {
    /// `Err` with the time left while a pause runs.
    ///
    /// # Errors
    /// The time until the pause ends.
    pub fn check(&self, now: Instant) -> Result<(), Duration> {
        match self.until {
            Some(u) if u > now => Err(u - now),
            _ => Ok(()),
        }
    }

    /// A request was denied (or nobody answered it).
    pub fn denied(&mut self, now: Instant) {
        self.denials = self.denials.saturating_add(1);
        if self.denials >= DENIALS_BEFORE_PAUSE {
            let pause = self.next.unwrap_or(PAUSE_FIRST);
            self.until = Some(now + pause);
            self.next = Some((pause * 2).min(PAUSE_MAX));
        }
    }

    /// A request was allowed.
    pub fn allowed(&mut self) {
        *self = Self::default();
    }

    /// Denials in a row so far.
    #[must_use]
    pub const fn denials(&self) -> u32 {
        self.denials
    }
}

#[cfg(test)]
mod tests;
