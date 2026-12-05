//! The pane host's decisions, apart from the system calls so that they
//! are tested on every system: who holds the pane, an arm and its
//! deadline, a claim, and when the pane ends and the host exits.
//!
//! The rule that matters most: a host never exits while its pane's program
//! may still be wanted (a pseudoconsole ends with the process that made
//! it). It exits when the program has ended and no claim is pending, when
//! nobody ever opened a pane, or when the pane was given up (nobody holds
//! it, nobody may claim it) and its job was ended.

use std::time::{Duration, Instant};

use crabitty_pty::hostwire::{HostMsg, SpawnMsg, Token};

/// A connection to the control pipe, numbered by the host.
pub(crate) type ConnId = u64;

/// How long the process that started the host has to ask for the pane.
pub(crate) const OPEN_WAIT: Duration = Duration::from_secs(10);
/// How long a pane closed with nobody holding it has to end before its
/// job is ended.
pub(crate) const END_GRACE: Duration = Duration::from_secs(5);
/// How long after ending the job the host still waits for the program's
/// end before it exits all the same.
pub(crate) const GIVE_UP: Duration = Duration::from_secs(5);

/// What the host does next.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Action {
    /// Start the program and give the pane to `conn` (`Opened`); then
    /// report with [`Host::started`].
    Start {
        /// The holder-to-be.
        conn: ConnId,
        /// What to start.
        spawn: SpawnMsg,
    },
    /// Give the pane to `conn` (`Claimed`); then report with
    /// [`Host::given`].
    Give {
        /// The claimant.
        conn: ConnId,
    },
    /// Resize the pseudoconsole.
    Resize([u16; 4]),
    /// Send `msg` on `conn`.
    Reply {
        /// The connection.
        conn: ConnId,
        /// The frame.
        msg: HostMsg,
    },
    /// Close `conn`.
    Hangup(ConnId),
    /// Close the pseudoconsole.
    ClosePane,
    /// Read and drop the output nobody reads.
    Drain,
    /// End every process of the pane's job.
    EndJob,
    /// Exit the host.
    Exit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pane {
    /// Not started yet.
    Waiting,
    /// The program runs.
    Running,
    /// The program has ended (or never started).
    Ended,
}

#[derive(Debug)]
struct Arm {
    token: Token,
    until: Instant,
}

/// The host's state.
#[derive(Debug)]
pub(crate) struct Host {
    owner_pid: u32,
    started: Instant,
    pane: Pane,
    holder: Option<ConnId>,
    arm: Option<Arm>,
    opening: Option<ConnId>,
    giving: Option<ConnId>,
    /// When the pane was closed with nobody holding it.
    abandoned: Option<Instant>,
    /// When its job was ended.
    job_ended: Option<Instant>,
}

fn refuse(conn: ConnId, why: &str) -> Vec<Action> {
    vec![
        Action::Reply {
            conn,
            msg: HostMsg::Failed(why.to_owned()),
        },
        Action::Hangup(conn),
    ]
}

impl Host {
    /// A host started by process `owner_pid` at `now`.
    pub(crate) fn new(owner_pid: u32, now: Instant) -> Self {
        Self {
            owner_pid,
            started: now,
            pane: Pane::Waiting,
            holder: None,
            arm: None,
            opening: None,
            giving: None,
            abandoned: None,
            job_ended: None,
        }
    }

    fn armed(&self, now: Instant) -> bool {
        self.arm.as_ref().is_some_and(|a| now < a.until)
    }

    /// A frame from `conn`, whose process is `peer_pid`.
    pub(crate) fn frame(
        &mut self,
        conn: ConnId,
        peer_pid: u32,
        msg: HostMsg,
        now: Instant,
    ) -> Vec<Action> {
        let holds = self.holder == Some(conn);
        match msg {
            HostMsg::Open { spawn, .. } => {
                // Only the process that started this host, only once.
                if self.pane == Pane::Waiting
                    && self.holder.is_none()
                    && self.opening.is_none()
                    && peer_pid == self.owner_pid
                {
                    self.opening = Some(conn);
                    vec![Action::Start { conn, spawn }]
                } else {
                    refuse(conn, "the pane host refused to start a program")
                }
            }
            // From a former holder (the pane was claimed meanwhile) these
            // are ignored, not refused: it may not know yet.
            HostMsg::Resize(size) if holds && self.pane == Pane::Running => {
                vec![Action::Resize(size)]
            }
            HostMsg::Close if holds && self.pane == Pane::Running => vec![Action::ClosePane],
            HostMsg::Resize(_) | HostMsg::Close => Vec::new(),
            HostMsg::Arm { token, deadline_ms } => {
                if holds && self.pane == Pane::Running {
                    self.arm = Some(Arm {
                        token,
                        until: now + Duration::from_millis(u64::from(deadline_ms)),
                    });
                    vec![Action::Reply {
                        conn,
                        msg: HostMsg::Armed,
                    }]
                } else {
                    vec![Action::Reply {
                        conn,
                        msg: HostMsg::Failed("only the pane's holder may arm it".to_owned()),
                    }]
                }
            }
            HostMsg::Claim { token } => {
                let ok = self.pane != Pane::Waiting
                    && self.giving.is_none()
                    && !holds
                    && self
                        .arm
                        .as_ref()
                        .is_some_and(|a| now < a.until && a.token.same(&token));
                if ok {
                    self.giving = Some(conn);
                    vec![Action::Give { conn }]
                } else {
                    refuse(conn, "the claim was refused")
                }
            }
            HostMsg::Opened(_) | HostMsg::Claimed(_) | HostMsg::Failed(_) | HostMsg::Armed => {
                vec![Action::Hangup(conn)]
            }
        }
    }

    /// The program of [`Action::Start`] started and was given to `conn`
    /// (`ok`), or not.
    pub(crate) fn started(&mut self, conn: ConnId, ok: bool) -> Vec<Action> {
        self.opening = None;
        if ok {
            self.pane = Pane::Running;
            self.holder = Some(conn);
            Vec::new()
        } else {
            self.pane = Pane::Ended;
            vec![Action::Exit]
        }
    }

    /// The pane of [`Action::Give`] went to `conn` (`ok`), or not (the arm
    /// stays).
    pub(crate) fn given(&mut self, conn: ConnId, ok: bool) -> Vec<Action> {
        self.giving = None;
        if !ok {
            return Vec::new();
        }
        // The claim is used up: the claimant is the holder now.
        self.holder = Some(conn);
        self.arm = None;
        if self.pane == Pane::Ended {
            vec![Action::Exit]
        } else {
            Vec::new()
        }
    }

    /// `conn` closed.
    pub(crate) fn gone(&mut self, conn: ConnId, now: Instant) -> Vec<Action> {
        if self.holder != Some(conn) {
            return Vec::new();
        }
        self.holder = None;
        if self.armed(now) {
            // A claim may still come.
            return Vec::new();
        }
        self.nobody_holds(now)
    }

    /// Nobody holds the pane and nobody may claim it.
    fn nobody_holds(&mut self, now: Instant) -> Vec<Action> {
        match self.pane {
            Pane::Waiting | Pane::Ended => vec![Action::Exit],
            Pane::Running if self.abandoned.is_none() => {
                self.abandoned = Some(now);
                vec![Action::ClosePane, Action::Drain]
            }
            Pane::Running => Vec::new(),
        }
    }

    /// The program ended (and the pseudoconsole was closed).
    pub(crate) fn child_exited(&mut self, now: Instant) -> Vec<Action> {
        self.pane = Pane::Ended;
        if self.armed(now) {
            // The claimant is to learn the end too.
            Vec::new()
        } else {
            vec![Action::Exit]
        }
    }

    /// Time passed (at [`Host::next_wake`] or later).
    pub(crate) fn tick(&mut self, now: Instant) -> Vec<Action> {
        if self.pane == Pane::Waiting && self.opening.is_none() && now >= self.started + OPEN_WAIT {
            return vec![Action::Exit];
        }
        let mut out = Vec::new();
        if self.arm.as_ref().is_some_and(|a| now >= a.until) {
            self.arm = None;
            if self.holder.is_none() {
                out.extend(self.nobody_holds(now));
            } else if self.pane == Pane::Ended {
                out.push(Action::Exit);
            }
        }
        if self.pane == Pane::Running
            && let Some(at) = self.abandoned
        {
            match self.job_ended {
                None if now >= at + END_GRACE => {
                    self.job_ended = Some(now);
                    out.push(Action::EndJob);
                }
                Some(j) if now >= j + GIVE_UP => out.push(Action::Exit),
                _ => {}
            }
        }
        out
    }

    /// When [`Host::tick`] has something to do next.
    pub(crate) fn next_wake(&self) -> Option<Instant> {
        let open = (self.pane == Pane::Waiting && self.opening.is_none())
            .then(|| self.started + OPEN_WAIT);
        let arm = self.arm.as_ref().map(|a| a.until);
        let end = match (self.pane, self.abandoned, self.job_ended) {
            (Pane::Running, Some(at), None) => Some(at + END_GRACE),
            (Pane::Running, Some(_), Some(j)) => Some(j + GIVE_UP),
            _ => None,
        };
        [open, arm, end].into_iter().flatten().min()
    }
}

#[cfg(test)]
mod tests {
    use crabitty_pty::hostwire::{ConptyMsg, TOKEN_LEN};

    use super::*;

    const OWNER: u32 = 100;
    const HOLDER: ConnId = 1;
    const CLAIMANT: ConnId = 2;

    fn spawn() -> SpawnMsg {
        SpawnMsg {
            program: "cmd.exe".into(),
            args: Vec::new(),
            cwd: None,
            inherit_env: true,
            env: Vec::new(),
            size: [80, 24, 0, 0],
            conpty: ConptyMsg::Auto,
        }
    }

    fn open() -> HostMsg {
        HostMsg::Open {
            token: Token([1; TOKEN_LEN]),
            spawn: spawn(),
        }
    }

    fn arm(ms: u32) -> HostMsg {
        HostMsg::Arm {
            token: Token([7; TOKEN_LEN]),
            deadline_ms: ms,
        }
    }

    fn claim(byte: u8) -> HostMsg {
        HostMsg::Claim {
            token: Token([byte; TOKEN_LEN]),
        }
    }

    /// A host whose owner opened the pane on `HOLDER`.
    fn running(t0: Instant) -> Host {
        let mut h = Host::new(OWNER, t0);
        assert_eq!(
            h.frame(HOLDER, OWNER, open(), t0),
            vec![Action::Start {
                conn: HOLDER,
                spawn: spawn()
            }]
        );
        assert!(h.started(HOLDER, true).is_empty());
        h
    }

    fn refused(conn: ConnId) -> Vec<Action> {
        refuse(conn, "the claim was refused")
    }

    /// Broken, this shows another process (not the one that started the
    /// host) starting a program in it, or a second program started.
    #[test]
    fn only_the_owner_opens_and_only_once() {
        let t0 = Instant::now();
        let mut h = Host::new(OWNER, t0);
        let out = h.frame(CLAIMANT, OWNER + 1, open(), t0);
        assert!(matches!(
            out[0],
            Action::Reply {
                conn: CLAIMANT,
                msg: HostMsg::Failed(_)
            }
        ));
        assert_eq!(out[1], Action::Hangup(CLAIMANT));
        let mut h = running(t0);
        let out = h.frame(CLAIMANT, OWNER, open(), t0);
        assert_eq!(out[1], Action::Hangup(CLAIMANT));
    }

    /// Broken, this shows a host that nobody asked for a pane staying
    /// alive for ever, or one exiting before its owner had time to ask.
    #[test]
    fn a_host_nobody_opens_exits_after_the_wait() {
        let t0 = Instant::now();
        let mut h = Host::new(OWNER, t0);
        assert_eq!(h.next_wake(), Some(t0 + OPEN_WAIT));
        assert!(h.tick(t0 + OPEN_WAIT - Duration::from_millis(1)).is_empty());
        assert_eq!(h.tick(t0 + OPEN_WAIT), vec![Action::Exit]);
    }

    /// Broken, this shows a pane whose holder died (without arming) left
    /// running where nobody can reach it, its job never ended, or the host
    /// exiting while the program still runs.
    #[test]
    fn a_holder_gone_without_arm_ends_the_pane() {
        let t0 = Instant::now();
        let mut h = running(t0);
        assert_eq!(h.gone(HOLDER, t0), vec![Action::ClosePane, Action::Drain]);
        assert_eq!(h.next_wake(), Some(t0 + END_GRACE));
        assert!(h.tick(t0 + END_GRACE - Duration::from_millis(1)).is_empty());
        assert_eq!(h.tick(t0 + END_GRACE), vec![Action::EndJob]);
        assert_eq!(h.child_exited(t0 + END_GRACE), vec![Action::Exit]);
    }

    /// Broken, this shows a host that waits for ever when its program
    /// does not end even after its job was ended.
    #[test]
    fn a_program_that_never_ends_is_given_up() {
        let t0 = Instant::now();
        let mut h = running(t0);
        h.gone(HOLDER, t0);
        h.tick(t0 + END_GRACE);
        assert_eq!(h.tick(t0 + END_GRACE + GIVE_UP), vec![Action::Exit]);
    }

    /// Broken, this shows a pane handed over with the right secret not
    /// reaching the claimant, the secret working twice, or the claimant
    /// not becoming the holder (whose leaving must then end the pane).
    #[test]
    fn an_armed_pane_goes_to_the_claimant_once() {
        let t0 = Instant::now();
        let mut h = running(t0);
        assert_eq!(
            h.frame(HOLDER, OWNER, arm(30_000), t0),
            vec![Action::Reply {
                conn: HOLDER,
                msg: HostMsg::Armed
            }]
        );
        assert_eq!(
            h.frame(CLAIMANT, 200, claim(7), t0),
            vec![Action::Give { conn: CLAIMANT }]
        );
        assert!(h.given(CLAIMANT, true).is_empty());
        // The former holder's orders and leaving change nothing now.
        assert!(h.frame(HOLDER, OWNER, HostMsg::Close, t0).is_empty());
        assert!(
            h.frame(HOLDER, OWNER, HostMsg::Resize([1, 1, 0, 0]), t0)
                .is_empty()
        );
        assert!(h.gone(HOLDER, t0).is_empty());
        // The same secret again: refused.
        assert_eq!(h.frame(3, 300, claim(7), t0), refused(3));
        // The new holder resizes, and its leaving ends the pane.
        assert_eq!(
            h.frame(CLAIMANT, 200, HostMsg::Resize([90, 30, 0, 0]), t0),
            vec![Action::Resize([90, 30, 0, 0])]
        );
        assert_eq!(h.gone(CLAIMANT, t0), vec![Action::ClosePane, Action::Drain]);
    }

    /// Broken, this shows a claim with a wrong secret, without an arm or
    /// after the arm's deadline being given the pane, or a wrong secret
    /// using up the arm so that the real claimant is refused.
    #[test]
    fn wrong_late_or_unarmed_claims_are_refused() {
        let t0 = Instant::now();
        let mut h = running(t0);
        assert_eq!(h.frame(CLAIMANT, 200, claim(7), t0), refused(CLAIMANT));
        h.frame(HOLDER, OWNER, arm(1_000), t0);
        assert_eq!(h.frame(3, 200, claim(8), t0), refused(3));
        assert_eq!(
            h.frame(4, 200, claim(7), t0),
            vec![Action::Give { conn: 4 }]
        );
        // The give failed (the claimant could not be reached): the arm
        // stays for another try, until its deadline.
        assert!(h.given(4, false).is_empty());
        let late = t0 + Duration::from_millis(1_000);
        assert_eq!(h.frame(5, 200, claim(7), late), refused(5));
    }

    /// Broken, this shows a process that does not hold the pane arming it
    /// (and so choosing who may take it).
    #[test]
    fn only_the_holder_arms() {
        let t0 = Instant::now();
        let mut h = running(t0);
        let out = h.frame(CLAIMANT, OWNER, arm(1_000), t0);
        assert!(matches!(
            out.as_slice(),
            [Action::Reply {
                conn: CLAIMANT,
                msg: HostMsg::Failed(_)
            }]
        ));
        assert_eq!(h.frame(CLAIMANT, 200, claim(7), t0), refused(CLAIMANT));
    }

    /// Broken, this shows an armed pane ended as soon as its holder left
    /// (a live upgrade would lose every pane), or kept after the deadline
    /// with nobody to take it.
    #[test]
    fn an_armed_pane_waits_for_its_claim_until_the_deadline() {
        let t0 = Instant::now();
        let mut h = running(t0);
        h.frame(HOLDER, OWNER, arm(30_000), t0);
        assert!(h.gone(HOLDER, t0).is_empty());
        let until = t0 + Duration::from_millis(30_000);
        assert_eq!(h.next_wake(), Some(until));
        assert!(h.tick(until - Duration::from_millis(1)).is_empty());
        assert_eq!(h.tick(until), vec![Action::ClosePane, Action::Drain]);
    }

    /// Broken, this shows a host exiting (and so losing what is left of
    /// the output and the exit) while a claim is pending, or staying after
    /// the program ended with nobody to claim it.
    #[test]
    fn the_program_ending_exits_unless_a_claim_is_pending() {
        let t0 = Instant::now();
        let mut h = running(t0);
        assert_eq!(h.child_exited(t0), vec![Action::Exit]);
        let mut h = running(t0);
        h.frame(HOLDER, OWNER, arm(30_000), t0);
        assert!(h.child_exited(t0).is_empty());
        assert_eq!(
            h.frame(CLAIMANT, 200, claim(7), t0),
            vec![Action::Give { conn: CLAIMANT }]
        );
        assert_eq!(h.given(CLAIMANT, true), vec![Action::Exit]);
        // Armed, ended, and nobody came: exit at the deadline.
        let mut h = running(t0);
        h.frame(HOLDER, OWNER, arm(1_000), t0);
        h.child_exited(t0);
        assert_eq!(
            h.tick(t0 + Duration::from_millis(1_000)),
            vec![Action::Exit]
        );
    }

    /// Broken, this shows a holder's close not reaching the pane, or
    /// frames meant for a holder accepted from anyone.
    #[test]
    fn the_holder_closes_and_resizes() {
        let t0 = Instant::now();
        let mut h = running(t0);
        assert_eq!(
            h.frame(HOLDER, OWNER, HostMsg::Close, t0),
            vec![Action::ClosePane]
        );
        assert!(h.frame(CLAIMANT, 200, HostMsg::Close, t0).is_empty());
        assert_eq!(
            h.frame(CLAIMANT, 200, HostMsg::Armed, t0),
            vec![Action::Hangup(CLAIMANT)]
        );
    }

    /// Broken, this shows a host that failed to start its program staying
    /// alive.
    #[test]
    fn a_failed_start_exits() {
        let t0 = Instant::now();
        let mut h = Host::new(OWNER, t0);
        h.frame(HOLDER, OWNER, open(), t0);
        assert_eq!(h.next_wake(), None);
        assert_eq!(h.started(HOLDER, false), vec![Action::Exit]);
    }
}
