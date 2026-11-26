//! Flow control and connection rules as pure decisions (spec 6.9, 6.10,
//! 6.11, 6.13): stream steps within credits, skip to a snapshot, the
//! resume conditions of ADR 0115, the client-to-daemon request rates, the
//! daemon-to-client gates (`Notify` per minute, one `ConfirmRequest` and
//! one `ClipboardRead` at a time, `ClipboardWrite` size) and the
//! connection clock (hello deadline, keepalive, idle timeout).
//!
//! Owner: WP-STREAM (spec 26.3). Nothing here does I/O or reads a clock:
//! every function takes `now`, so each rule is tested on its own. The
//! threads that apply them are in [`crate::conn`] and [`crate::stream`].
//! The record credits themselves are `crabitty_session_proto::Credits`.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crabitty_session_proto::Limits;
use crabitty_session_proto::ids::Instance;
use crabitty_session_proto::msg::{ControlMsg, ResumePane};

/// The smallest skip threshold (spec 6.9; ADR 0115 condition 4).
pub const SKIP_MIN_BYTES: u64 = 256 << 10;

/// Largest encoded record (a `Data` record of 65 536 bytes plus its tag
/// and length): a step reads records only when at least this much (or the
/// whole backlog) fits in the credit, so the window is never exceeded.
pub const RECORD_MAX_BYTES: u64 = 65_536 + 5;

/// Record bytes put into one `Output` message at most (our choice: well
/// under the 1 MiB cap of 6.13, so the stream lane's round robin between
/// panes stays fine-grained).
pub const OUTPUT_BATCH_BYTES: u64 = 256 << 10;

/// Screen-mode snapshots per second per pane at most (spec 6.5).
pub const SCREEN_SNAPSHOTS_PER_S: u32 = 30;

/// Send a `Ping` after this long without sending anything (spec 6.11).
pub const PING_AFTER: Duration = Duration::from_secs(5);

/// The daemon pings this much later than [`PING_AFTER`] (still "after 5 s
/// without sending"): a client pings on the same 5 s clock, and its ping,
/// arriving first, is answered with a `Pong` that restarts the daemon's
/// clock. Both sides pinging each other at the same instant would double
/// an idle connection's wake-ups (spec 22 idle budget).
pub const DAEMON_PING_SLACK: Duration = Duration::from_millis(750);

/// Close a connection after this long without receiving anything (spec
/// 6.11).
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// A daemon-to-client prompt gate (one `ConfirmRequest`, one
/// `ClipboardRead` in flight) reopens after this long without an answer
/// (our choice; 6.13 says "one at a time" and is silent on a client that
/// never answers, which would otherwise close the gate for the
/// connection's life).
pub const PROMPT_GATE_EXPIRY: Duration = Duration::from_secs(300);

/// Skip threshold (spec 6.9): a client further behind the ring head than
/// this is skipped to a fresh snapshot.
#[must_use]
pub fn skip_threshold(snapshot_estimate: u64) -> u64 {
    SKIP_MIN_BYTES.max(snapshot_estimate.saturating_mul(2))
}

// ------------------------------------------------------------------ rates

/// A token bucket: `per_s` tokens a second, at most `burst` held. Pure:
/// the caller passes the time.
#[derive(Clone, Debug)]
pub struct Rate {
    per_s: f64,
    burst: f64,
    tokens: f64,
    last: Option<Instant>,
}

impl Rate {
    /// A full bucket of `burst` tokens refilled at `per_s` a second.
    #[must_use]
    pub fn new(per_s: u64, burst: u64) -> Self {
        Self {
            per_s: per_s.max(1) as f64,
            burst: burst.max(1) as f64,
            tokens: burst.max(1) as f64,
            last: None,
        }
    }

    /// One second's worth of burst (the request rates of 6.13).
    #[must_use]
    pub fn per_second(per_s: u32) -> Self {
        Self::new(u64::from(per_s), u64::from(per_s))
    }

    fn refill(&mut self, now: Instant) {
        if let Some(last) = self.last {
            let dt = now.saturating_duration_since(last).as_secs_f64();
            self.tokens = (self.tokens + dt * self.per_s).min(self.burst);
        }
        self.last = Some(now);
    }

    /// Takes `n` tokens if they are there.
    pub fn try_take(&mut self, now: Instant, n: u64) -> bool {
        self.refill(now);
        let n = n as f64;
        if self.tokens >= n {
            self.tokens -= n;
            true
        } else {
            false
        }
    }

    /// Takes `n` tokens (`None`), or says how long to wait before asking
    /// again (`Some`); a request larger than the burst is allowed once
    /// the bucket is full, leaving it in debt (input back-pressure: the
    /// reader sleeps and the socket pushes back on the client).
    pub fn take_or_wait(&mut self, now: Instant, n: u64) -> Option<Duration> {
        self.refill(now);
        let n = n as f64;
        if self.tokens >= n || self.tokens >= self.burst {
            self.tokens -= n;
            return None;
        }
        let need = n.min(self.burst) - self.tokens;
        Some(Duration::from_secs_f64((need / self.per_s).max(0.0005)))
    }
}

/// A client's request rates (spec 6.13): intents 50/s, history 20/s,
/// blobs 50/s, resyncs 5/s per pane, input 8 MiB/s.
#[derive(Clone, Debug)]
pub struct ClientRates {
    /// `Intent`.
    pub intents: Rate,
    /// `HistoryRequest`.
    pub history: Rate,
    /// `BlobRequest`.
    pub blobs: Rate,
    /// `Input` bytes.
    pub input: Rate,
    resync: Vec<(u64, Rate)>,
    resync_per_s: u32,
}

/// Panes whose resync bucket is remembered at most (the oldest is
/// forgotten first; a forgotten pane starts with a full bucket again,
/// which costs at most one burst).
const RESYNC_PANES: usize = 1024;

impl ClientRates {
    /// The rates of `l`.
    #[must_use]
    pub fn new(l: &Limits) -> Self {
        Self {
            intents: Rate::per_second(l.intents_per_s),
            history: Rate::per_second(l.history_per_s),
            blobs: Rate::per_second(l.blob_per_s),
            input: Rate::new(l.input_bytes_per_s, l.input_bytes_per_s),
            resync: Vec::new(),
            resync_per_s: l.resync_per_s,
        }
    }

    /// A `ResyncRequest` for `pane` is within its rate.
    pub fn resync(&mut self, now: Instant, pane: u64) -> bool {
        if let Some(i) = self.resync.iter().position(|(p, _)| *p == pane) {
            return self.resync[i].1.try_take(now, 1);
        }
        if self.resync.len() >= RESYNC_PANES {
            self.resync.remove(0);
        }
        let mut r = Rate::per_second(self.resync_per_s);
        let ok = r.try_take(now, 1);
        self.resync.push((pane, r));
        ok
    }
}

/// Logs a recurring condition at most once a minute (spec 6.8: refused
/// read-only input is logged once per minute; 6.13: violations once per
/// connection use [`LogGate::once`]).
#[derive(Clone, Debug, Default)]
pub struct LogGate {
    last: Option<Instant>,
    suppressed: u64,
}

impl LogGate {
    /// Whether to log now; returns how many occurrences were suppressed
    /// since the last log line.
    pub fn per_minute(&mut self, now: Instant) -> Option<u64> {
        match self.last {
            Some(t) if now.saturating_duration_since(t) < Duration::from_secs(60) => {
                self.suppressed += 1;
                None
            }
            _ => {
                self.last = Some(now);
                Some(std::mem::take(&mut self.suppressed))
            }
        }
    }

    /// Whether to log now: only the first time.
    pub fn once(&mut self, now: Instant) -> bool {
        if self.last.is_some() {
            self.suppressed += 1;
            return false;
        }
        self.last = Some(now);
        true
    }
}

// ------------------------------------------------------------------ stream steps

/// What a byte-mode stream knows about one pane at a scheduling turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamPos {
    /// The next position to send from.
    pub next: u64,
    /// The ring's head.
    pub head: u64,
    /// The ring's oldest position held.
    pub oldest: u64,
    /// Record credit for the pane now (`Credits::room`).
    pub room: u64,
    /// Credit left on the connection (`conn_window - outstanding`).
    pub conn_room: u64,
    /// Size of the last snapshot of this pane (0: none yet).
    pub estimate: u64,
    /// A snapshot is due (first subscription, skip, resync, failed
    /// resume).
    pub need_snapshot: bool,
}

/// The scheduler's next step for one pane (spec 6.9).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamStep {
    /// Nothing to send.
    Idle,
    /// Data waits for credit (an ack).
    Wait,
    /// Send records from `next`, at most this many bytes.
    Records {
        /// Bytes at most (at least one whole record fits).
        max: u64,
    },
    /// Stop streaming: the client fell too far behind or its position was
    /// overwritten. A snapshot follows once credit allows.
    Skip,
    /// Send a fresh snapshot at the head now.
    Snapshot,
}

/// Decides one pane's step (spec 6.9). A due snapshot is sent once the
/// connection has credit left (records of other panes keep flowing
/// meanwhile); records are sent only when at least one whole record, or
/// the whole backlog, fits in the pane's credit.
#[must_use]
pub fn stream_step(p: &StreamPos) -> StreamStep {
    if p.need_snapshot {
        return if p.conn_room > 0 {
            StreamStep::Snapshot
        } else {
            StreamStep::Wait
        };
    }
    if p.next == p.head {
        return StreamStep::Idle;
    }
    if p.next < p.oldest || p.next > p.head {
        return StreamStep::Skip;
    }
    let behind = p.head - p.next;
    if behind > skip_threshold(p.estimate) {
        return StreamStep::Skip;
    }
    if p.room < behind.min(RECORD_MAX_BYTES) {
        return StreamStep::Wait;
    }
    StreamStep::Records {
        max: p.room.min(OUTPUT_BATCH_BYTES),
    }
}

/// When a screen-mode pane's next screen may go at the earliest, if one
/// is owed (`head` moved past the last screen sent, its ack arrived): the
/// rate limit of [`SCREEN_SNAPSHOTS_PER_S`]. `None` when nothing is owed
/// or it waits for an ack (a command wakes the scheduler then).
#[must_use]
pub fn screen_due_at(
    head: u64,
    last_sent: Option<(u64, Instant)>,
    awaiting_ack: bool,
) -> Option<Instant> {
    match last_sent {
        Some((seq, at)) if !awaiting_ack && head != seq => {
            Some(at + Duration::from_secs(1) / SCREEN_SNAPSHOTS_PER_S)
        }
        _ => None,
    }
}

/// Whether a screen-mode pane gets a new snapshot now (spec 6.5): it
/// changed since the last one, at most 30 a second, and the previous one
/// was acknowledged ("within credit": one screen snapshot in flight).
#[must_use]
pub fn screen_due(
    head: u64,
    last_sent: Option<(u64, Instant)>,
    awaiting_ack: bool,
    now: Instant,
) -> bool {
    match last_sent {
        None => true,
        Some((seq, at)) => {
            !awaiting_ack
                && head != seq
                && now.saturating_duration_since(at)
                    >= Duration::from_secs(1) / SCREEN_SNAPSHOTS_PER_S
        }
    }
}

// ------------------------------------------------------------------ resume

/// What the daemon can say about a resumed pane's digest at the client's
/// `applied_seq` (ADR 0115 condition 5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DigestCheck {
    /// The client supplied none (digest 0).
    NotSupplied,
    /// The daemon's engine digest at that position equals the client's.
    Match,
    /// It differs.
    Mismatch,
    /// The daemon cannot tell (the position is neither the head nor right
    /// after a `Digest` record).
    Unknown,
}

/// The daemon's side of a resumed pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResumeFacts {
    /// The pane's current instance.
    pub instance: Instance,
    /// Ring bounds.
    pub oldest: u64,
    /// Ring head.
    pub head: u64,
    /// The client's conformance revision equals the daemon's.
    pub same_conformance: bool,
    /// Snapshot estimate for the skip threshold (0: unknown).
    pub estimate: u64,
    /// The digest comparison.
    pub digest: DigestCheck,
}

/// Why a resume needs a fresh snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResumeVerdict {
    /// Replay records from the client's `applied_seq`.
    Replay {
        /// The position.
        from: u64,
    },
    /// A fresh snapshot, for the reason given.
    Snapshot(&'static str),
}

/// The five conditions of ADR 0115 (spec 6.10). A supplied digest the
/// daemon cannot check counts as a mismatch (our choice: a snapshot is
/// always correct, a replay onto a diverged mirror is not).
#[must_use]
pub fn resume_verdict(r: &ResumePane, f: &ResumeFacts) -> ResumeVerdict {
    if r.instance != f.instance {
        return ResumeVerdict::Snapshot("another instance");
    }
    if r.applied_seq < f.oldest || r.applied_seq > f.head {
        return ResumeVerdict::Snapshot("position not in the ring");
    }
    if !f.same_conformance {
        return ResumeVerdict::Snapshot("conformance revision differs");
    }
    if f.head - r.applied_seq > skip_threshold(f.estimate) {
        return ResumeVerdict::Snapshot("backlog over the skip threshold");
    }
    match f.digest {
        DigestCheck::NotSupplied | DigestCheck::Match => ResumeVerdict::Replay {
            from: r.applied_seq,
        },
        DigestCheck::Mismatch => ResumeVerdict::Snapshot("digest differs"),
        DigestCheck::Unknown => ResumeVerdict::Snapshot("digest cannot be checked"),
    }
}

// ------------------------------------------------------------------ daemon → client gates

/// Why a daemon-to-client message was dropped (spec 6.13, "drop and
/// count").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dropped {
    /// Over 30 `Notify` a minute.
    NotifyRate,
    /// A `ConfirmRequest` while another is unanswered.
    ConfirmBusy,
    /// A `ClipboardRead` while another is unanswered.
    ClipboardReadBusy,
    /// A `ClipboardWrite` over 1 MiB.
    ClipboardTooLarge,
}

/// The daemon-to-client caps of 6.13 that depend on the connection's
/// state.
#[derive(Clone, Debug)]
pub struct OutboundGate {
    notify_per_min: usize,
    clipboard_bytes: usize,
    notify: VecDeque<Instant>,
    confirm: Option<(u64, Instant)>,
    /// An approval prompt is open (session-control 6.3): it shares the
    /// one-at-a-time gate with `ConfirmRequest`, so a plugin's question
    /// and a program's write are never asked together. The daemon closes
    /// every approval prompt it opens (`ApprovalClosed`).
    approval: Option<(u64, Instant)>,
    clip_read: Option<(u64, Instant)>,
}

impl OutboundGate {
    /// The caps of `l`.
    #[must_use]
    pub fn new(l: &Limits) -> Self {
        Self {
            notify_per_min: l.notify_per_min as usize,
            clipboard_bytes: l.clipboard_bytes,
            notify: VecDeque::new(),
            confirm: None,
            approval: None,
            clip_read: None,
        }
    }

    fn open(slot: &mut Option<(u64, Instant)>, now: Instant) -> bool {
        match slot {
            Some((_, at)) if now.saturating_duration_since(*at) < PROMPT_GATE_EXPIRY => false,
            _ => {
                *slot = None;
                true
            }
        }
    }

    /// Whether `m` may be sent now; admitting it records it.
    pub fn admit(&mut self, m: &ControlMsg, now: Instant) -> Result<(), Dropped> {
        match m {
            ControlMsg::Notify { .. } => {
                while let Some(t) = self.notify.front() {
                    if now.saturating_duration_since(*t) >= Duration::from_secs(60) {
                        self.notify.pop_front();
                    } else {
                        break;
                    }
                }
                if self.notify.len() >= self.notify_per_min {
                    return Err(Dropped::NotifyRate);
                }
                self.notify.push_back(now);
            }
            ControlMsg::ConfirmRequest(p) => {
                if !Self::open(&mut self.confirm, now) || !Self::open(&mut self.approval, now) {
                    return Err(Dropped::ConfirmBusy);
                }
                self.confirm = Some((p.id, now));
            }
            ControlMsg::ApprovalRequest { id, .. } => {
                if !Self::open(&mut self.confirm, now) || !Self::open(&mut self.approval, now) {
                    return Err(Dropped::ConfirmBusy);
                }
                self.approval = Some((*id, now));
            }
            ControlMsg::ApprovalClosed { id, .. } => {
                if self.approval.is_some_and(|(a, _)| a == *id) {
                    self.approval = None;
                }
            }
            ControlMsg::ClipboardRead { id, .. } => {
                if !Self::open(&mut self.clip_read, now) {
                    return Err(Dropped::ClipboardReadBusy);
                }
                self.clip_read = Some((*id, now));
            }
            ControlMsg::ClipboardWrite { data, .. } if data.len() > self.clipboard_bytes => {
                return Err(Dropped::ClipboardTooLarge);
            }
            _ => {}
        }
        Ok(())
    }

    /// A client's answer arrived: the matching gate reopens.
    pub fn answered(&mut self, m: &ControlMsg) {
        match m {
            ControlMsg::ConfirmAnswer { id, .. } if self.confirm.is_some_and(|(c, _)| c == *id) => {
                self.confirm = None;
            }
            ControlMsg::ClipboardAnswer { id, .. }
                if self.clip_read.is_some_and(|(c, _)| c == *id) =>
            {
                self.clip_read = None;
            }
            _ => {}
        }
    }
}

// ------------------------------------------------------------------ clock

/// What the connection clock asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClockAction {
    /// Nothing.
    None,
    /// Send a `Ping` (nothing sent for 5 s).
    Ping,
    /// Close: the hello did not arrive in time, or nothing was received
    /// for 30 s.
    Timeout,
}

/// Hello deadline, keepalive and idle timeout of one connection (spec
/// 6.3, 6.11, 6.13).
#[derive(Clone, Copy, Debug)]
pub struct ConnClock {
    /// When the connection was accepted.
    pub started: Instant,
    /// The hello deadline (spec 6.3: 5 s, preamble included).
    pub hello_timeout: Duration,
    /// Close after this long without receiving anything ([`IDLE_TIMEOUT`]).
    pub idle_timeout: Duration,
    /// Ping after this long without sending anything ([`PING_AFTER`]).
    pub ping_after: Duration,
    /// The hello exchange finished.
    pub hello_done: bool,
    /// Last byte received.
    pub last_rx: Instant,
    /// Last byte sent.
    pub last_tx: Instant,
}

impl ConnClock {
    /// A connection accepted at `now`, with the spec's idle and keepalive
    /// times.
    #[must_use]
    pub fn new(now: Instant, hello_timeout: Duration) -> Self {
        Self {
            started: now,
            hello_timeout,
            idle_timeout: IDLE_TIMEOUT,
            ping_after: PING_AFTER,
            hello_done: false,
            last_rx: now,
            last_tx: now,
        }
    }

    /// When [`ConnClock::check`] may next answer something other than
    /// `None` (the scheduler sleeps until then when nothing else wakes it).
    #[must_use]
    pub fn next_deadline(&self) -> Instant {
        if !self.hello_done {
            return self.started + self.hello_timeout;
        }
        (self.last_rx + self.idle_timeout).min(self.last_tx + self.ping_after)
    }

    /// The action due at `now`.
    #[must_use]
    pub fn check(&self, now: Instant) -> ClockAction {
        if !self.hello_done {
            return if now.saturating_duration_since(self.started) >= self.hello_timeout {
                ClockAction::Timeout
            } else {
                ClockAction::None
            };
        }
        if now.saturating_duration_since(self.last_rx) >= self.idle_timeout {
            ClockAction::Timeout
        } else if now.saturating_duration_since(self.last_tx) >= self.ping_after {
            ClockAction::Ping
        } else {
            ClockAction::None
        }
    }
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_session_proto::Credits;
    use crabitty_session_proto::ids::{PaneId, SessionId};
    use crabitty_session_proto::msg::{ClipboardKind, ConfirmChoice, ConfirmPrompt, Notification};

    fn t0() -> Instant {
        Instant::now()
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn skip_threshold_is_the_larger_of_256_kib_and_twice_the_estimate() {
        assert_eq!(skip_threshold(0), 256 << 10);
        assert_eq!(skip_threshold(100 << 10), 256 << 10);
        assert_eq!(skip_threshold(1 << 20), 2 << 20);
        assert_eq!(skip_threshold(u64::MAX), u64::MAX);
    }

    fn pos() -> StreamPos {
        StreamPos {
            next: 1000,
            head: 1000,
            oldest: 0,
            room: 1 << 20,
            conn_room: 8 << 20,
            estimate: 0,
            need_snapshot: false,
        }
    }

    #[test]
    fn stream_steps() {
        assert_eq!(stream_step(&pos()), StreamStep::Idle);
        let p = StreamPos {
            head: 1100,
            ..pos()
        };
        assert_eq!(
            stream_step(&p),
            StreamStep::Records {
                max: OUTPUT_BATCH_BYTES
            }
        );
        // Small credit: the whole small backlog must fit.
        assert_eq!(stream_step(&StreamPos { room: 99, ..p }), StreamStep::Wait);
        assert_eq!(
            stream_step(&StreamPos { room: 100, ..p }),
            StreamStep::Records { max: 100 }
        );
        // A large backlog needs room for one maximal record.
        let big = StreamPos {
            head: 1000 + 200_000,
            room: RECORD_MAX_BYTES - 1,
            ..pos()
        };
        assert_eq!(stream_step(&big), StreamStep::Wait);
        assert_eq!(
            stream_step(&StreamPos {
                room: RECORD_MAX_BYTES,
                ..big
            }),
            StreamStep::Records {
                max: RECORD_MAX_BYTES
            }
        );
        // No credit at all.
        assert_eq!(stream_step(&StreamPos { room: 0, ..p }), StreamStep::Wait);
    }

    #[test]
    fn a_client_too_far_behind_is_skipped() {
        let p = StreamPos {
            next: 0,
            head: (256 << 10) + 1,
            ..pos()
        };
        assert_eq!(stream_step(&p), StreamStep::Skip);
        // Twice a large estimate raises the threshold.
        assert!(matches!(
            stream_step(&StreamPos {
                estimate: 200 << 10,
                ..p
            }),
            StreamStep::Records { .. }
        ));
        // Overwritten: older than the ring holds.
        let o = StreamPos {
            next: 10,
            oldest: 11,
            head: 20,
            ..pos()
        };
        assert_eq!(stream_step(&o), StreamStep::Skip);
        // A position beyond the head (cannot happen; still a skip).
        assert_eq!(
            stream_step(&StreamPos {
                next: 30,
                head: 20,
                ..pos()
            }),
            StreamStep::Skip
        );
    }

    #[test]
    fn a_due_snapshot_waits_for_connection_credit() {
        let p = StreamPos {
            need_snapshot: true,
            conn_room: 0,
            ..pos()
        };
        assert_eq!(stream_step(&p), StreamStep::Wait);
        assert_eq!(
            stream_step(&StreamPos { conn_room: 1, ..p }),
            StreamStep::Snapshot
        );
    }

    #[test]
    fn credits_skip_and_resume_cycle() {
        // A slow client: records within the pane window, then a skip once
        // the backlog passes the threshold, then a snapshot restarts the
        // credit at the head.
        let l = Limits::default();
        let mut c = Credits::new(&l);
        let pane = PaneId(1);
        let inst = Instance(1);
        c.start(pane, inst, 0);
        let mut next = 0u64;
        let mut head = 0u64;
        let mut skipped = false;
        for _ in 0..100 {
            head += 64 << 10;
            let p = StreamPos {
                next,
                head,
                oldest: head.saturating_sub(4 << 20),
                room: c.room(pane),
                conn_room: (l.conn_window as u64) - c.outstanding(),
                estimate: 30 << 10,
                need_snapshot: false,
            };
            match stream_step(&p) {
                StreamStep::Records { max } => {
                    let n = max.min(head - next);
                    next += n;
                    c.sent(pane, next);
                }
                StreamStep::Skip => {
                    skipped = true;
                    c.stop(pane);
                    break;
                }
                StreamStep::Wait | StreamStep::Idle | StreamStep::Snapshot => {}
            }
            // The client never acks: credit runs out at 1 MiB.
            assert!(c.outstanding() <= l.pane_window as u64);
        }
        assert!(skipped, "a client that never acks is skipped");
        assert_eq!(c.outstanding(), 0);
        c.start(pane, inst, head);
        assert_eq!(c.room(pane), l.pane_window as u64);
        // Acks of the old stream are ignored.
        assert_eq!(c.ack(pane, inst, 10), Ok(false));
    }

    #[test]
    fn screen_mode_pacing() {
        let t = t0();
        assert!(screen_due(5, None, false, t));
        assert!(
            !screen_due(5, Some((5, t)), false, t + ms(100)),
            "unchanged"
        );
        assert!(!screen_due(6, Some((5, t)), false, t + ms(10)), "30/s");
        assert!(screen_due(6, Some((5, t)), false, t + ms(34)));
        assert!(!screen_due(6, Some((5, t)), true, t + ms(100)), "unacked");
    }

    fn facts() -> ResumeFacts {
        ResumeFacts {
            instance: Instance(3),
            oldest: 100,
            head: 1000,
            same_conformance: true,
            estimate: 0,
            digest: DigestCheck::NotSupplied,
        }
    }

    fn rp(seq: u64) -> ResumePane {
        ResumePane {
            pane: PaneId(1),
            instance: Instance(3),
            applied_seq: seq,
            digest: 0,
        }
    }

    #[test]
    fn resume_needs_all_five_conditions() {
        assert_eq!(
            resume_verdict(&rp(500), &facts()),
            ResumeVerdict::Replay { from: 500 }
        );
        assert_eq!(
            resume_verdict(&rp(1000), &facts()),
            ResumeVerdict::Replay { from: 1000 }
        );
        let other = ResumePane {
            instance: Instance(2),
            ..rp(500)
        };
        assert!(matches!(
            resume_verdict(&other, &facts()),
            ResumeVerdict::Snapshot(_)
        ));
        assert!(matches!(
            resume_verdict(&rp(99), &facts()),
            ResumeVerdict::Snapshot(_)
        ));
        assert!(matches!(
            resume_verdict(&rp(1001), &facts()),
            ResumeVerdict::Snapshot(_)
        ));
        let f = ResumeFacts {
            same_conformance: false,
            ..facts()
        };
        assert!(matches!(
            resume_verdict(&rp(500), &f),
            ResumeVerdict::Snapshot(_)
        ));
        let f = ResumeFacts {
            oldest: 0,
            head: 1 << 20,
            ..facts()
        };
        assert!(matches!(
            resume_verdict(&rp(0), &f),
            ResumeVerdict::Snapshot("backlog over the skip threshold")
        ));
        for (d, replay) in [
            (DigestCheck::Match, true),
            (DigestCheck::Mismatch, false),
            (DigestCheck::Unknown, false),
        ] {
            let f = ResumeFacts {
                digest: d,
                ..facts()
            };
            assert_eq!(
                matches!(resume_verdict(&rp(500), &f), ResumeVerdict::Replay { .. }),
                replay,
                "{d:?}"
            );
        }
    }

    #[test]
    fn request_rates_of_6_13() {
        let l = Limits::default();
        let mut r = ClientRates::new(&l);
        let t = t0();
        let n = (0..100).filter(|_| r.intents.try_take(t, 1)).count();
        assert_eq!(n, 50, "intents 50/s");
        let n = (0..100).filter(|_| r.history.try_take(t, 1)).count();
        assert_eq!(n, 20, "history 20/s");
        let n = (0..100).filter(|_| r.blobs.try_take(t, 1)).count();
        assert_eq!(n, 50, "blobs 50/s");
        let n = (0..100).filter(|_| r.resync(t, 7)).count();
        assert_eq!(n, 5, "resync 5/s per pane");
        assert!(r.resync(t, 8), "another pane has its own bucket");
        // Refill: a second later the full rate is back.
        let n = (0..100)
            .filter(|_| r.intents.try_take(t + ms(1000), 1))
            .count();
        assert_eq!(n, 50);
        // Half a second refills half.
        let n = (0..100)
            .filter(|_| r.history.try_take(t + ms(500), 1))
            .count();
        assert_eq!(n, 10);
    }

    #[test]
    fn input_back_pressure_at_8_mib_per_second() {
        let l = Limits::default();
        let mut r = ClientRates::new(&l);
        let t = t0();
        let chunk = 64 << 10;
        let mut sent = 0u64;
        let mut now = t;
        // Push 16 MiB as fast as the bucket allows, sleeping as told.
        while sent < 16 << 20 {
            match r.input.take_or_wait(now, chunk) {
                None => sent += chunk,
                Some(d) => now += d,
            }
        }
        let took = now.duration_since(t);
        // The first 8 MiB is the burst; the next 8 MiB takes ~1 s.
        assert!(took >= ms(950) && took <= ms(1100), "{took:?}");
    }

    #[test]
    fn a_message_larger_than_the_burst_still_passes_on_a_full_bucket() {
        let mut r = Rate::new(10, 10);
        let t = t0();
        assert_eq!(r.take_or_wait(t, 100), None);
        assert!(r.take_or_wait(t, 1).is_some(), "in debt now");
    }

    #[test]
    fn log_gates() {
        let mut g = LogGate::default();
        let t = t0();
        assert_eq!(g.per_minute(t), Some(0));
        assert_eq!(g.per_minute(t + ms(1000)), None);
        assert_eq!(g.per_minute(t + ms(2000)), None);
        assert_eq!(g.per_minute(t + ms(61_000)), Some(2));
        let mut g = LogGate::default();
        assert!(g.once(t));
        assert!(!g.once(t + ms(120_000)));
    }

    fn notify() -> ControlMsg {
        ControlMsg::Notify {
            delivery: Notification {
                event_id: "e".into(),
                title: "t".into(),
                body: "b".into(),
                urgency: 1,
                session: Some(SessionId(1)),
                pane: None,
                plugin: None,
            },
        }
    }

    fn confirm(id: u64) -> ControlMsg {
        ControlMsg::ConfirmRequest(ConfirmPrompt {
            id,
            plugin: "p".into(),
            title: "t".into(),
            detail: "d".into(),
            accept: "Allow".into(),
            destructive: false,
            always: false,
        })
    }

    #[test]
    fn notify_is_capped_at_30_a_minute() {
        let mut g = OutboundGate::new(&Limits::default());
        let t = t0();
        for i in 0..30 {
            assert_eq!(g.admit(&notify(), t + ms(i)), Ok(()));
        }
        assert_eq!(g.admit(&notify(), t + ms(31)), Err(Dropped::NotifyRate));
        assert_eq!(g.admit(&notify(), t + ms(59_000)), Err(Dropped::NotifyRate));
        assert_eq!(g.admit(&notify(), t + ms(60_000)), Ok(()));
    }

    fn approval(id: u64) -> ControlMsg {
        use crabitty_session_proto::control::{ApprovalKind, ControlTransport};
        ControlMsg::ApprovalRequest {
            id,
            control: 1,
            label: String::new(),
            pid: None,
            uid: None,
            transport: ControlTransport::Local,
            token: None,
            pane: Some(PaneId(1)),
            kind: ApprovalKind::Run,
            bytes: b"x\r".to_vec(),
            sha256: [0; 32],
            replay_of: None,
            may_grant: false,
            expires_ms: 0,
        }
    }

    fn approval_closed(id: u64) -> ControlMsg {
        ControlMsg::ApprovalClosed {
            id,
            why: crabitty_session_proto::control::ApprovalEnd::Answered,
        }
    }

    #[test]
    fn a_plugin_question_and_an_approval_prompt_are_never_open_together() {
        let mut g = OutboundGate::new(&Limits::default());
        let t = t0();
        assert_eq!(g.admit(&approval(1), t), Ok(()));
        assert_eq!(g.admit(&confirm(1), t), Err(Dropped::ConfirmBusy));
        assert_eq!(g.admit(&approval(2), t), Err(Dropped::ConfirmBusy));
        // Closing another prompt changes nothing; closing this one reopens.
        assert_eq!(g.admit(&approval_closed(9), t), Ok(()));
        assert_eq!(g.admit(&confirm(1), t), Err(Dropped::ConfirmBusy));
        assert_eq!(g.admit(&approval_closed(1), t), Ok(()));
        assert_eq!(g.admit(&confirm(1), t), Ok(()));
        assert_eq!(g.admit(&approval(2), t), Err(Dropped::ConfirmBusy));
        g.answered(&ControlMsg::ConfirmAnswer {
            id: 1,
            choice: ConfirmChoice::Decline,
        });
        assert_eq!(g.admit(&approval(2), t), Ok(()));
    }

    #[test]
    fn one_confirm_and_one_clipboard_read_at_a_time() {
        let mut g = OutboundGate::new(&Limits::default());
        let t = t0();
        assert_eq!(g.admit(&confirm(1), t), Ok(()));
        assert_eq!(g.admit(&confirm(2), t), Err(Dropped::ConfirmBusy));
        // An answer to another id does not reopen it.
        g.answered(&ControlMsg::ConfirmAnswer {
            id: 9,
            choice: ConfirmChoice::Decline,
        });
        assert_eq!(g.admit(&confirm(2), t), Err(Dropped::ConfirmBusy));
        g.answered(&ControlMsg::ConfirmAnswer {
            id: 1,
            choice: ConfirmChoice::Accept,
        });
        assert_eq!(g.admit(&confirm(2), t), Ok(()));
        // Expiry reopens a gate the client never answered.
        assert_eq!(g.admit(&confirm(3), t + PROMPT_GATE_EXPIRY + ms(1)), Ok(()));

        let read = |id| ControlMsg::ClipboardRead {
            id,
            pane: PaneId(1),
            kind: ClipboardKind::Clipboard,
        };
        assert_eq!(g.admit(&read(1), t), Ok(()));
        assert_eq!(g.admit(&read(2), t), Err(Dropped::ClipboardReadBusy));
        g.answered(&ControlMsg::ClipboardAnswer { id: 1, data: None });
        assert_eq!(g.admit(&read(2), t), Ok(()));
    }

    #[test]
    fn clipboard_writes_over_1_mib_are_dropped() {
        let mut g = OutboundGate::new(&Limits::default());
        let w = |n| ControlMsg::ClipboardWrite {
            pane: PaneId(1),
            kind: ClipboardKind::Clipboard,
            data: vec![b'a'; n],
        };
        assert_eq!(g.admit(&w(1 << 20), t0()), Ok(()));
        assert_eq!(
            g.admit(&w((1 << 20) + 1), t0()),
            Err(Dropped::ClipboardTooLarge)
        );
    }

    #[test]
    fn the_clock_enforces_hello_keepalive_and_idle() {
        let t = t0();
        let mut c = ConnClock::new(t, Duration::from_secs(5));
        assert_eq!(c.check(t + ms(4999)), ClockAction::None);
        assert_eq!(c.check(t + ms(5000)), ClockAction::Timeout);
        c.hello_done = true;
        c.last_rx = t + ms(1000);
        c.last_tx = t + ms(1000);
        assert_eq!(c.check(t + ms(5999)), ClockAction::None);
        assert_eq!(c.check(t + ms(6000)), ClockAction::Ping);
        c.last_tx = t + ms(30_000);
        assert_eq!(c.check(t + ms(30_999)), ClockAction::None);
        assert_eq!(c.check(t + ms(31_000)), ClockAction::Timeout);
    }
}
