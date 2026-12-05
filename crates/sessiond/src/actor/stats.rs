//! Figures of the session's machine (feature `HOST_STATS`): a connection
//! subscribes (`StatsSubscribe`, which replaces its last subscription) and
//! is sent a sample (`HostStats`) at once and then once each period it
//! asked for, until `StatsUnsubscribe` or until it goes.
//!
//! - **One sampler thread, only while somebody subscribes.** The actor
//!   never samples: reading a disk may block for as long as a hung network
//!   mount lets it. The thread is started by the first subscription and
//!   ends when the last one goes (its channel is dropped; it is not
//!   waited for, so a hung disk never holds the actor). It samples at the
//!   period of whichever subscription is due, so the smallest period asked
//!   sets its pace, and sends each subscriber its own sample at its own
//!   period, straight to the connection.
//! - **Guests.** A peer from another account is sent no disk (the free
//!   space of the owner's folders is the owner's to know) and no command:
//!   those parts of its subscription are dropped and the rest is served.
//! - **Commands.** A subscription names commands, never a command line.
//!   A name is run only when this machine's own
//!   `[sessiond.status_command.NAME]` defines it, through
//!   `crabitty_hoststat::command` with its `Slot` (one run of a name at a
//!   time, on a short thread of its own so that a slow command never
//!   holds the samples back), never for a guest and never for a
//!   connection that may not write (a read-only ceiling, or attached
//!   read-only, checked again at each sample). A name the machine does
//!   not define is left out of the samples. A name runs again at most
//!   every [`COMMAND_EVERY`], or at the subscription's period when that is
//!   longer; a sample carries its last output (the first line, cleaned).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_config::status_bar::StatusCommandDef;
use crabitty_hoststat::command::{Slot, Spec};
use crabitty_hoststat::{Sample, Sampler, What};
use crabitty_session_proto::features;
use crabitty_session_proto::host_stats::{
    Battery, BatteryState, DiskStat, HostSample, STATS_BATTERY, STATS_COMMANDS_MAX, STATS_CPU,
    STATS_DISK, STATS_DISKS_MAX, STATS_LOAD, STATS_MEM, STATS_UPTIME, clamp_every, command_name_ok,
    command_output, disk_path_ok,
};
use crabitty_session_proto::msg::{ControlMsg, Message, Role};

use super::{Actor, ActorHandle, lock, now_ms};
use crate::msg::ConnId;

/// The machine's own table of commands a status bar may name.
pub(crate) type CommandTable = BTreeMap<String, StatusCommandDef>;

/// A command runs again at most this often (the default interval of a
/// status bar's command item), or at the period of the subscription that
/// names it when that is longer.
pub(crate) const COMMAND_EVERY: Duration = Duration::from_secs(10);

/// What one connection asked for, as far as it may have it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Asked {
    every: Duration,
    what: u32,
    /// Each disk asked for, at its place in the request; `None` for one
    /// that cannot be read (not an absolute folder after `~`).
    disks: Vec<Option<PathBuf>>,
    /// Valid names, without repeats, for a connection that may run them;
    /// whether this machine defines them is decided when the plan is made.
    commands: Vec<String>,
    guest: bool,
}

/// One subscription as the sampler thread serves it.
#[derive(Clone, Debug)]
struct PlanSub {
    conn: ConnId,
    every: Duration,
    what: u32,
    disks: Vec<Option<PathBuf>>,
    /// The commands this machine defines, with what to run.
    commands: Vec<(String, Spec, Duration)>,
    guest: bool,
}

/// The actor's side of the sampler thread.
#[derive(Debug)]
struct Worker {
    tx: Sender<Vec<PlanSub>>,
}

/// The actor's state for the machine's figures.
#[derive(Debug, Default)]
pub(super) struct Stats {
    subs: BTreeMap<ConnId, Asked>,
    commands: CommandTable,
    worker: Option<Worker>,
    /// Sampler threads alive now (one, or for a moment two while an ended
    /// one finishes a blocked read).
    live: Arc<AtomicUsize>,
    /// Samples taken since the daemon started (tests).
    taken: Arc<AtomicU64>,
}

impl Stats {
    /// The machine's command table at start.
    pub(super) fn new(commands: CommandTable) -> Self {
        Self {
            commands,
            ..Self::default()
        }
    }
}

/// The folder a subscription names, as the sampler reads it: `~` and `~/`
/// are the daemon's home folder; anything that is not an absolute folder
/// then is not read.
fn disk_path(s: &str) -> Option<PathBuf> {
    if !disk_path_ok(s) {
        return None;
    }
    let home = || {
        std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
    };
    let rest = s
        .strip_prefix("~/")
        .or_else(|| s.strip_prefix("~\\").filter(|_| cfg!(windows)));
    let p = if s == "~" {
        home()?
    } else if let Some(rest) = rest {
        home()?.join(rest)
    } else {
        PathBuf::from(s)
    };
    p.is_absolute().then_some(p)
}

/// The figures of `what` (the wire bits) as the sampler names them.
fn what_of(bits: u32) -> What {
    What {
        cpu: bits & STATS_CPU != 0,
        load: bits & STATS_LOAD != 0,
        memory: bits & STATS_MEM != 0,
        battery: bits & STATS_BATTERY != 0,
        uptime: bits & STATS_UPTIME != 0,
    }
}

/// The wire's battery state of the sampler's. The wire has no "not
/// charging" (on mains, neither full nor filling, as under a charge
/// limit): it goes as `Unknown`, which a bar shows as no state, rather
/// than as `Full`, which would be untrue.
fn battery_state(s: crabitty_hoststat::BatteryState) -> BatteryState {
    match s {
        crabitty_hoststat::BatteryState::Charging => BatteryState::Charging,
        crabitty_hoststat::BatteryState::Discharging => BatteryState::Discharging,
        crabitty_hoststat::BatteryState::Full => BatteryState::Full,
        crabitty_hoststat::BatteryState::NotCharging | crabitty_hoststat::BatteryState::Unknown => {
            BatteryState::Unknown
        }
    }
}

/// One subscriber's sample: the figures it asked for out of `base`, its
/// disks out of `disks`, its commands' last outputs, at `at_ms`. A guest's
/// is stripped of disks and commands whatever its plan says.
fn sample_for(
    sub: &PlanSub,
    base: &Sample,
    disks: &HashMap<PathBuf, Option<crabitty_hoststat::Space>>,
    outputs: &HashMap<String, String>,
    may_run: bool,
    at_ms: u64,
) -> HostSample {
    let w = sub.what;
    let mut s = HostSample {
        at_ms,
        cpu_permille: base
            .cpu_permille
            .filter(|_| w & STATS_CPU != 0)
            .map(|p| p.min(1000)),
        load_x100: base
            .load
            .filter(|_| w & STATS_LOAD != 0)
            .map(|l| [l.one, l.five, l.fifteen]),
        mem_total: base.memory.filter(|_| w & STATS_MEM != 0).map(|m| m.total),
        mem_avail: base.memory.filter(|_| w & STATS_MEM != 0).map(|m| m.free),
        swap_total: base.swap.filter(|_| w & STATS_MEM != 0).map(|m| m.total),
        swap_free: base.swap.filter(|_| w & STATS_MEM != 0).map(|m| m.free),
        disks: Vec::new(),
        battery: base
            .battery
            .filter(|_| w & STATS_BATTERY != 0)
            .map(|b| Battery {
                percent: b.percent.min(100),
                state: battery_state(b.state),
            }),
        uptime_s: base.uptime_secs.filter(|_| w & STATS_UPTIME != 0),
        commands: Vec::new(),
    };
    if w & STATS_DISK != 0 {
        for (i, d) in sub.disks.iter().enumerate().take(STATS_DISKS_MAX) {
            let Some(p) = d else { continue };
            let space = disks.get(p).copied().flatten();
            s.disks.push(DiskStat {
                index: u8::try_from(i).unwrap_or(u8::MAX),
                free: space.map(|x| x.free),
                total: space.map(|x| x.total),
            });
        }
    }
    if may_run {
        for (name, ..) in sub.commands.iter().take(STATS_COMMANDS_MAX) {
            if let Some(out) = outputs.get(name) {
                s.commands.push((name.clone(), command_output(out)));
            }
        }
    }
    if sub.guest {
        s.strip_for_guest();
    }
    s
}

/// What the sampler thread keeps between samples.
struct Thread {
    h: ActorHandle,
    rx: Receiver<Vec<PlanSub>>,
    plan: Vec<(PlanSub, Instant)>,
    sampler: Sampler,
    slots: HashMap<String, Slot>,
    last_run: HashMap<String, Instant>,
    outputs: Arc<Mutex<HashMap<String, String>>>,
    taken: Arc<AtomicU64>,
}

/// Counts a live sampler thread for as long as it lives.
struct Alive(Arc<AtomicUsize>);

impl Drop for Alive {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Thread {
    fn run(mut self) {
        loop {
            let next = self.plan.iter().map(|(_, at)| *at).min();
            let got = match next {
                Some(at) => self
                    .rx
                    .recv_timeout(at.saturating_duration_since(Instant::now())),
                None => self.rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match got {
                Ok(mut plan) => {
                    // The newest plan wins.
                    while let Ok(p) = self.rx.try_recv() {
                        plan = p;
                    }
                    self.replan(plan);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            self.tick(Instant::now());
        }
    }

    /// A new plan: a subscription that did not change keeps its time; a
    /// new or changed one is due at once.
    fn replan(&mut self, plan: Vec<PlanSub>) {
        let now = Instant::now();
        let old: HashMap<ConnId, (PlanSub, Instant)> = self
            .plan
            .drain(..)
            .map(|(p, at)| (p.conn, (p, at)))
            .collect();
        self.plan = plan
            .into_iter()
            .map(|p| {
                let at = match old.get(&p.conn) {
                    Some((o, at))
                        if o.every == p.every
                            && o.what == p.what
                            && o.disks == p.disks
                            && o.guest == p.guest
                            && o.commands == p.commands =>
                    {
                        *at
                    }
                    _ => now,
                };
                (p, at)
            })
            .collect();
        // Outputs of names nobody asks for any more go.
        let named: BTreeSet<&str> = self
            .plan
            .iter()
            .flat_map(|(p, _)| p.commands.iter().map(|(n, ..)| n.as_str()))
            .collect();
        lock(&self.outputs).retain(|n, _| named.contains(n.as_str()));
        self.slots.retain(|n, _| named.contains(n.as_str()));
        self.last_run.retain(|n, _| named.contains(n.as_str()));
        // Every figure any subscription asks for, so that the processor's
        // count goes on from one sample to the next.
        let union = self.plan.iter().fold(0, |a, (p, _)| a | p.what);
        self.sampler.reconfigure(what_of(union), Vec::new());
    }

    /// Whether the connection may have commands run for it now: not
    /// attached read-only (its route says so; a read-only ceiling was
    /// refused at subscription).
    fn may_run(&self, conn: ConnId) -> bool {
        self.h
            .0
            .routes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&conn)
            .is_none_or(|r| r.role == Role::ReadWrite)
    }

    /// Starts the runs of the commands due for `subs`.
    fn start_commands(&mut self, due: &[usize], now: Instant) {
        // Each name, with the shortest gap any subscriber due allows.
        let mut runs: BTreeMap<String, (Spec, Duration, Duration)> = BTreeMap::new();
        for &i in due {
            let (p, _) = &self.plan[i];
            if p.guest || !self.may_run(p.conn) {
                continue;
            }
            for (name, spec, timeout) in &p.commands {
                let gap = COMMAND_EVERY.max(p.every);
                runs.entry(name.clone())
                    .and_modify(|e| e.2 = e.2.min(gap))
                    .or_insert((spec.clone(), *timeout, gap));
            }
        }
        for (name, (spec, timeout, gap)) in runs {
            if self
                .last_run
                .get(&name)
                .is_some_and(|at| now.saturating_duration_since(*at) < gap)
            {
                continue;
            }
            let slot = self.slots.entry(name.clone()).or_default();
            let Some(taken) = slot.try_take() else {
                continue;
            };
            self.last_run.insert(name.clone(), now);
            let outputs = Arc::clone(&self.outputs);
            let _ = std::thread::Builder::new()
                .name("sessiond-stats-command".into())
                .spawn(move || match taken.run(&spec, timeout) {
                    Ok(o) => {
                        lock(&outputs).insert(name, command_output(&o.line));
                    }
                    Err(_) => {
                        lock(&outputs).remove(&name);
                    }
                });
        }
    }

    /// Samples and sends what is due at `now`.
    fn tick(&mut self, now: Instant) {
        let due: Vec<usize> = (0..self.plan.len())
            .filter(|&i| self.plan[i].1 <= now)
            .collect();
        if due.is_empty() {
            return;
        }
        self.start_commands(&due, now);
        let base = self.sampler.sample();
        self.taken.fetch_add(1, Ordering::Relaxed);
        // The disks of the subscriptions due, each read once, four at a
        // time (what one sampler reads).
        let paths: Vec<PathBuf> = due
            .iter()
            .flat_map(|&i| {
                let p = &self.plan[i].0;
                let wanted = p.what & STATS_DISK != 0 && !p.guest;
                p.disks.iter().flatten().filter(move |_| wanted).cloned()
            })
            .collect::<BTreeSet<PathBuf>>()
            .into_iter()
            .collect();
        let mut disks = HashMap::new();
        for chunk in paths.chunks(crabitty_hoststat::MAX_DISKS) {
            let read = Sampler::new(What::NONE, chunk.to_vec()).sample();
            for d in read.disks {
                disks.insert(d.path, d.space);
            }
        }
        let outputs = lock(&self.outputs).clone();
        let at_ms = now_ms();
        for &i in &due {
            let conn = self.plan[i].0.conn;
            let may_run = !self.plan[i].0.guest && self.may_run(conn);
            let sample = sample_for(&self.plan[i].0, &base, &disks, &outputs, may_run, at_ms);
            if let Some(info) = self.h.port(conn)
                && info.features & features::HOST_STATS != 0
            {
                let _ = info
                    .port
                    .send(Message::Control(ControlMsg::HostStats(sample)));
            }
            // The next one a period on; a thread that fell behind skips the
            // samples it missed rather than sending them all at once.
            let (sub, at) = &mut self.plan[i];
            let mut next = *at + sub.every;
            if next <= now {
                next = now + sub.every;
            }
            *at = next;
        }
    }
}

impl Actor {
    /// `StatsSubscribe`: replaces the connection's subscription.
    pub(super) fn stats_subscribe(
        &mut self,
        conn: ConnId,
        every_ms: u32,
        what: u32,
        disks: Vec<String>,
        commands: Vec<String>,
    ) {
        let Some(info) = self.conn_info(conn) else {
            return;
        };
        if info.features & features::HOST_STATS == 0 {
            return;
        }
        let guest = self.is_guest(conn);
        // Commands: never for a guest, never for a connection that may not
        // write (a read-only ceiling, or attached read-only).
        let may_run = !guest && self.may_write(conn);
        let disks = if guest || what & STATS_DISK == 0 {
            Vec::new()
        } else {
            disks
                .iter()
                .take(STATS_DISKS_MAX)
                .map(|d| disk_path(d))
                .collect()
        };
        let mut names: Vec<String> = Vec::new();
        if may_run {
            for n in commands {
                if names.len() == STATS_COMMANDS_MAX {
                    break;
                }
                if command_name_ok(&n) && !names.contains(&n) {
                    names.push(n);
                }
            }
        }
        self.stats.subs.insert(
            conn,
            Asked {
                every: Duration::from_millis(u64::from(clamp_every(every_ms))),
                what,
                disks,
                commands: names,
                guest,
            },
        );
        self.stats_push();
    }

    /// `StatsUnsubscribe`, and a connection that went.
    pub(super) fn stats_unsubscribe(&mut self, conn: ConnId) {
        if self.stats.subs.remove(&conn).is_some() {
            self.stats_push();
        }
    }

    /// The machine's command table changed (a reload).
    pub(super) fn stats_commands(&mut self, table: CommandTable) {
        if self.stats.commands != table {
            self.stats.commands = table;
            if !self.stats.subs.is_empty() {
                self.stats_push();
            }
        }
    }

    /// Hands the sampler thread its new plan; starts it for the first
    /// subscription and lets it end after the last.
    fn stats_push(&mut self) {
        if self.stats.subs.is_empty() {
            // Dropping the channel ends the thread; it is not waited for.
            self.stats.worker = None;
            return;
        }
        let plan: Vec<PlanSub> = self
            .stats
            .subs
            .iter()
            .map(|(conn, a)| PlanSub {
                conn: *conn,
                every: a.every,
                what: a.what,
                disks: a.disks.clone(),
                commands: a
                    .commands
                    .iter()
                    .filter_map(|n| {
                        let d = self.stats.commands.get(n)?;
                        Some((n.clone(), Spec::Argv(d.argv.clone()), d.timeout.as_std()))
                    })
                    .collect(),
                guest: a.guest,
            })
            .collect();
        if self.stats.worker.is_none() {
            let (tx, rx) = mpsc::channel();
            let union = plan.iter().fold(0, |a, p| a | p.what);
            let live = Arc::clone(&self.stats.live);
            live.fetch_add(1, Ordering::AcqRel);
            let alive = Alive(live);
            let thread = Thread {
                h: self.h.clone(),
                rx,
                plan: Vec::new(),
                sampler: Sampler::new(what_of(union), Vec::new()),
                slots: HashMap::new(),
                last_run: HashMap::new(),
                outputs: Arc::new(Mutex::new(HashMap::new())),
                taken: Arc::clone(&self.stats.taken),
            };
            let spawned = std::thread::Builder::new()
                .name("sessiond-stats".into())
                .spawn(move || {
                    let _alive = alive;
                    thread.run();
                });
            if spawned.is_err() {
                // The guard went with the closure: the count is right.
                return;
            }
            self.stats.worker = Some(Worker { tx });
        }
        if let Some(w) = &self.stats.worker
            && w.tx.send(plan).is_err()
        {
            self.stats.worker = None;
        }
    }

    /// Tests: sampler threads alive, samples taken.
    #[cfg(test)]
    pub(super) fn stats_counts(&self) -> (usize, u64) {
        (
            self.stats.live.load(Ordering::Acquire),
            self.stats.taken.load(Ordering::Relaxed),
        )
    }
}

#[cfg(test)]
mod tests;
