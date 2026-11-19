//! The relay agent: the daemon key's requests to its relay (spec 15.2,
//! 15.4): enrolment, heartbeats on time, `bye` on a clean stop, watches
//! and status. A state machine over an injected [`Clock`]: the daemon's
//! relay-agent thread calls [`RelayAgent::tick`] when
//! [`RelayAgent::next_due_ms`] has come, and the other methods on demand,
//! from that one thread, so the daemon key never has two requests in
//! flight to one relay (the [`Sequencer`] refuses it anyway).

use std::sync::Arc;

use crabitty_crypto::{Identity, PublicKey};
use serde::Serialize;

use crate::answers::{
    self, DaemonStatus, EnrollAnswer, ErrorCode, expect_status, sealed_framing_ok,
};
use crate::encoding::{b64_encode, hex_encode};
use crate::hosted::{PushOutcome, SignedBy};
use crate::{
    Clock, EnrollToken, Exchange, HttpRequest, RelayError, RelayUrl, Role, Sequencer, SignedCall,
    enroll_pop,
};

/// Longest heartbeat interval the relay accepts (one day, 15.3).
pub const MAX_INTERVAL_S: u64 = 86_400;
/// Longest deadline the relay accepts (seven days, 15.3).
pub const MAX_DEADLINE_S: u64 = 7 * 86_400;

/// A heartbeat interval and deadline in seconds (spec 15.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Intervals {
    /// Seconds between heartbeats.
    pub interval_s: u64,
    /// Seconds without one before the host is unreachable.
    pub deadline_s: u64,
}

impl Default for Intervals {
    /// 60 s and 180 s (spec 15.4).
    fn default() -> Self {
        Self {
            interval_s: 60,
            deadline_s: 180,
        }
    }
}

impl Intervals {
    /// Checks the bounds every relay applies: an interval of 1 s to one
    /// day and a deadline of at least twice the interval and at most seven
    /// days. A relay's own floor (10 s, or 1 s with `--dev`) is its to
    /// enforce (`bad_request`).
    pub fn check(self) -> Result<Self, RelayError> {
        if self.interval_s == 0
            || self.interval_s > MAX_INTERVAL_S
            || self.deadline_s < self.interval_s.saturating_mul(2)
            || self.deadline_s > MAX_DEADLINE_S
        {
            return Err(RelayError::Invalid(
                "intervals (1 s to 1 day; deadline at least twice the interval, at most 7 days)",
            ));
        }
        Ok(self)
    }
}

/// The last heartbeat's outcome.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BeatResult {
    /// None sent yet.
    Never,
    /// Accepted (wall clock, Unix ms).
    Ok {
        /// When.
        at_ms: u64,
    },
    /// Failed (wall clock, Unix ms).
    Failed {
        /// When.
        at_ms: u64,
        /// Why.
        error: RelayError,
    },
}

#[derive(Serialize)]
struct EnrollBody<'a> {
    key: &'a str,
    pop: &'a str,
    interval_s: u64,
    deadline_s: u64,
}

#[derive(Serialize)]
struct IntervalsBody {
    interval_s: u64,
    deadline_s: u64,
}

#[derive(Serialize)]
struct WatchBody<'a> {
    device: &'a str,
    unreachable: &'a str,
    recovered: &'a str,
    /// Supporter-services 10.4 (relay `WIRE.md`, "Notices by push"): the
    /// relay also pushes the notices to the device's push registrations.
    /// Left out when false, so a Phase 5 body is unchanged.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    push: bool,
}

/// The daemon key's client for one relay.
pub struct RelayAgent {
    relay: RelayUrl,
    id: Arc<Identity>,
    seqs: Arc<Sequencer>,
    clock: Arc<dyn Clock>,
    /// What the daemon wants.
    desired: Intervals,
    /// What the relay last accepted.
    confirmed: Intervals,
    enrolled: bool,
    stopped: bool,
    next_beat_mono: u64,
    last: BeatResult,
}

impl std::fmt::Debug for RelayAgent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayAgent")
            .field("relay", &self.relay.origin())
            .field("key", &self.id.key_id().hex())
            .field("desired", &self.desired)
            .field("confirmed", &self.confirmed)
            .field("enrolled", &self.enrolled)
            .field("stopped", &self.stopped)
            .field("last", &self.last)
            .finish_non_exhaustive()
    }
}

impl RelayAgent {
    /// An agent for `relay` signing with `id`. `enrolled` says whether the
    /// daemon's state records an enrolment with this relay (with the
    /// intervals given); an enrolled agent's first heartbeat is due at
    /// once.
    pub fn new(
        relay: RelayUrl,
        id: Arc<Identity>,
        seqs: Arc<Sequencer>,
        clock: Arc<dyn Clock>,
        intervals: Intervals,
        enrolled: bool,
    ) -> Result<Self, RelayError> {
        let intervals = intervals.check()?;
        let now = clock.mono_ms();
        Ok(Self {
            relay,
            id,
            seqs,
            clock,
            desired: intervals,
            confirmed: intervals,
            enrolled,
            stopped: false,
            next_beat_mono: now,
            last: BeatResult::Never,
        })
    }

    /// The relay.
    #[must_use]
    pub fn relay(&self) -> &RelayUrl {
        &self.relay
    }

    /// Whether this agent is enrolled.
    #[must_use]
    pub fn is_enrolled(&self) -> bool {
        self.enrolled
    }

    /// The intervals the relay last accepted.
    #[must_use]
    pub fn intervals(&self) -> Intervals {
        self.confirmed
    }

    /// The last heartbeat's outcome.
    #[must_use]
    pub fn last(&self) -> &BeatResult {
        &self.last
    }

    fn call(&self) -> SignedCall<'_> {
        SignedCall {
            relay: &self.relay,
            id: &*self.id,
            seqs: &self.seqs,
            clock: &*self.clock,
            role: Role::Daemon,
        }
    }

    /// The interval the schedule uses: the shorter of the accepted and the
    /// wanted one, so a change the relay has not yet accepted never lets
    /// the relay's deadline pass.
    fn schedule_interval_ms(&self) -> u64 {
        self.confirmed
            .interval_s
            .min(self.desired.interval_s)
            .saturating_mul(1000)
    }

    /// Enrols the identity with `token` (spec 15.2 step 2): `POST
    /// /v1/enroll` with the proof of possession. Re-enrolling is
    /// idempotent at the relay. On success heartbeats start one interval
    /// later. The answer's key id must be this identity's.
    pub fn enroll(
        &mut self,
        ex: &dyn Exchange,
        token: &EnrollToken,
    ) -> Result<EnrollAnswer, RelayError> {
        let point = self.id.public().sec1();
        let key = b64_encode(&point);
        let pop = b64_encode(&enroll_pop(&self.id, token));
        let body = serde_json::to_vec(&EnrollBody {
            key: &key,
            pop: &pop,
            interval_s: self.desired.interval_s,
            deadline_s: self.desired.deadline_s,
        })
        .map_err(|_| RelayError::Invalid("enrolment body"))?;
        // The header value is a copy of the token that the exchange owns
        // (and passes to the helper process); it is not wiped.
        let r = HttpRequest {
            method: "POST".into(),
            url: self.relay.url("/v1/enroll"),
            headers: vec![
                ("Authorization".into(), format!("Bearer {}", token.as_str())),
                ("Content-Type".into(), "application/json".into()),
            ],
            body,
        };
        let answer = ex.exchange(r).map_err(RelayError::Exchange)?;
        expect_status(&answer, 201)?;
        let a = answers::parse_enroll(&answer.body)?;
        if a.daemon != self.id.key_id().0 {
            return Err(RelayError::Malformed(
                "enrolment answer: another key id".into(),
            ));
        }
        self.enrolled_now();
        Ok(a)
    }

    /// Enrols the identity by presenting a relay grant instead of a token
    /// (supporter-services spec 10.1; [`crate::enroll_with_grant`]). On
    /// success heartbeats start one interval later, as after
    /// [`RelayAgent::enroll`].
    pub fn enroll_with_grant(
        &mut self,
        ex: &dyn Exchange,
        grant: &str,
    ) -> Result<EnrollAnswer, RelayError> {
        let a = crate::hosted::enroll_with_grant(ex, &self.relay, &*self.id, grant, self.desired)?;
        self.enrolled_now();
        Ok(a)
    }

    /// Renews the relay grant (10.1, [`crate::renew_grant`]); a renewal
    /// ends a `lapsed` state, and the next heartbeat is sent at once.
    pub fn renew_grant(&mut self, ex: &dyn Exchange, grant: &str) -> Result<(), RelayError> {
        if !self.enrolled {
            return Err(RelayError::NotEnrolled);
        }
        crate::hosted::renew_grant(ex, &self.signed_by(), grant)?;
        if self.is_lapsed() {
            self.next_beat_mono = self.clock.mono_ms();
        }
        Ok(())
    }

    /// Sends a sealed push payload through this relay in the daemon role
    /// (10.3, [`crate::send_push`]), from the agent's thread like every
    /// other request of the daemon key.
    pub fn send_push(
        &mut self,
        ex: &dyn Exchange,
        push_id: &[u8; 16],
        sealed: &[u8],
        collapse: Option<&[u8; 16]>,
    ) -> Result<PushOutcome, RelayError> {
        if !self.enrolled {
            return Err(RelayError::NotEnrolled);
        }
        crate::hosted::send_push(ex, &self.signed_by(), push_id, sealed, collapse)
    }

    /// Whether the last heartbeat was refused `lapsed` (10.1): the relay
    /// grant expired without renewal, no alarm fires for this daemon and
    /// its watchers are told when monitoring ends.
    #[must_use]
    pub fn is_lapsed(&self) -> bool {
        matches!(&self.last, BeatResult::Failed { error, .. } if error.code() == Some(ErrorCode::Lapsed))
    }

    fn signed_by(&self) -> SignedBy<'_> {
        SignedBy {
            relay: &self.relay,
            key: &*self.id,
            seqs: &self.seqs,
            clock: &*self.clock,
        }
    }

    fn enrolled_now(&mut self) {
        self.enrolled = true;
        self.stopped = false;
        self.confirmed = self.desired;
        self.next_beat_mono = self
            .clock
            .mono_ms()
            .saturating_add(self.schedule_interval_ms());
    }

    /// The relay's clock minus this one at enrolment, in ms (positive: the
    /// relay is ahead). Beyond ±300 s every signed request would be
    /// refused as `stale`; the daemon shows it.
    #[must_use]
    pub fn clock_skew_ms(&self, a: &EnrollAnswer) -> i128 {
        i128::from(a.relay_time) - i128::from(self.clock.wall_ms())
    }

    /// Changes the intervals. The next heartbeat carries them; until the
    /// relay accepts them the schedule keeps the shorter interval.
    pub fn set_intervals(&mut self, iv: Intervals) -> Result<(), RelayError> {
        self.desired = iv.check()?;
        let now = self.clock.mono_ms();
        self.next_beat_mono = self
            .next_beat_mono
            .min(now.saturating_add(self.schedule_interval_ms()));
        Ok(())
    }

    /// When the next heartbeat is due (monotonic ms), if heartbeats run.
    #[must_use]
    pub fn next_due_ms(&self) -> Option<u64> {
        (self.enrolled && !self.stopped).then_some(self.next_beat_mono)
    }

    /// Sends the heartbeat if it is due. `None` if nothing was due.
    pub fn tick(&mut self, ex: &dyn Exchange) -> Option<Result<(), RelayError>> {
        let due = self.next_due_ms()?;
        (self.clock.mono_ms() >= due).then(|| self.heartbeat(ex))
    }

    /// Sends a heartbeat now (`POST /v1/heartbeat`, with the new intervals
    /// when they changed). The next one is due one interval after this
    /// attempt, whatever its outcome (a failed heartbeat is retried at the
    /// next interval; nothing is queued, spec 15.4). A success resumes
    /// heartbeats after [`RelayAgent::bye`].
    pub fn heartbeat(&mut self, ex: &dyn Exchange) -> Result<(), RelayError> {
        if !self.enrolled {
            return Err(RelayError::NotEnrolled);
        }
        let started = self.clock.mono_ms();
        self.next_beat_mono = started.saturating_add(self.schedule_interval_ms());
        let change = self.desired != self.confirmed;
        let body = if change {
            serde_json::to_vec(&IntervalsBody {
                interval_s: self.desired.interval_s,
                deadline_s: self.desired.deadline_s,
            })
            .map_err(|_| RelayError::Invalid("heartbeat body"))?
        } else {
            Vec::new()
        };
        let result = self
            .call()
            .send(ex, "POST", "/v1/heartbeat", body)
            .and_then(|a| expect_status(&a, 204));
        let at_ms = self.clock.wall_ms();
        match &result {
            Ok(()) => {
                self.stopped = false;
                if change {
                    self.confirmed = self.desired;
                    self.next_beat_mono = started.saturating_add(self.schedule_interval_ms());
                }
                self.last = BeatResult::Ok { at_ms };
            }
            Err(e) => {
                self.last = BeatResult::Failed {
                    at_ms,
                    error: e.clone(),
                };
            }
        }
        result
    }

    /// Sends `bye` (a clean stop, spec 15.4: the relay pauses the daemon
    /// until its next heartbeat) and stops the heartbeats, whether or not
    /// the relay answered.
    pub fn bye(&mut self, ex: &dyn Exchange) -> Result<(), RelayError> {
        if !self.enrolled {
            return Err(RelayError::NotEnrolled);
        }
        self.stopped = true;
        self.call()
            .send(ex, "POST", "/v1/bye", Vec::new())
            .and_then(|a| expect_status(&a, 204))
    }

    /// Registers or replaces a watch (`PUT /v1/watch/{handle}`): the
    /// watcher's device key and the two notices sealed for it.
    ///
    /// # Errors
    /// As [`put_watch_with`](Self::put_watch_with).
    pub fn put_watch(
        &mut self,
        ex: &dyn Exchange,
        handle: &[u8; 16],
        device: &PublicKey,
        unreachable: &[u8],
        recovered: &[u8],
    ) -> Result<(), RelayError> {
        self.put_watch_with(ex, handle, device, unreachable, recovered, false)
    }

    /// [`put_watch`](Self::put_watch) with the watch's push flag
    /// (supporter-services 10.4): with `push` the relay also sends each
    /// fired notice to the device's push registrations (`"push": true` in
    /// the body; without it the body is the Phase 5 one).
    ///
    /// # Errors
    /// Not enrolled, a malformed sealed notice (refused before sending),
    /// the exchange, or the relay's refusal.
    pub fn put_watch_with(
        &mut self,
        ex: &dyn Exchange,
        handle: &[u8; 16],
        device: &PublicKey,
        unreachable: &[u8],
        recovered: &[u8],
        push: bool,
    ) -> Result<(), RelayError> {
        if !self.enrolled {
            return Err(RelayError::NotEnrolled);
        }
        if !sealed_framing_ok(unreachable) || !sealed_framing_ok(recovered) {
            return Err(RelayError::Invalid("sealed notice"));
        }
        let (d, u, r) = (
            b64_encode(&device.sec1()),
            b64_encode(unreachable),
            b64_encode(recovered),
        );
        let body = serde_json::to_vec(&WatchBody {
            device: &d,
            unreachable: &u,
            recovered: &r,
            push,
        })
        .map_err(|_| RelayError::Invalid("watch body"))?;
        let target = format!("/v1/watch/{}", hex_encode(handle));
        self.call()
            .send(ex, "PUT", &target, body)
            .and_then(|a| expect_status(&a, 204))
    }

    /// Deletes a watch (`DELETE /v1/watch/{handle}`). A watch the relay
    /// does not hold for this daemon (`not_found`) counts as deleted.
    pub fn delete_watch(&mut self, ex: &dyn Exchange, handle: &[u8; 16]) -> Result<(), RelayError> {
        if !self.enrolled {
            return Err(RelayError::NotEnrolled);
        }
        let target = format!("/v1/watch/{}", hex_encode(handle));
        match self
            .call()
            .send(ex, "DELETE", &target, Vec::new())
            .and_then(|a| expect_status(&a, 204))
        {
            Err(e) if e.code() == Some(ErrorCode::NotFound) => Ok(()),
            other => other,
        }
    }

    /// The relay's view of this daemon (`GET /v1/status`).
    pub fn status(&mut self, ex: &dyn Exchange) -> Result<DaemonStatus, RelayError> {
        if !self.enrolled {
            return Err(RelayError::NotEnrolled);
        }
        let a = self.call().send(ex, "GET", "/v1/status", Vec::new())?;
        expect_status(&a, 200)?;
        answers::parse_status(&a.body)
    }
}
