//! What the status line shows besides the session itself: the figures of
//! the session's machine, the time, and the first line of the person's
//! commands (`[status_bar]`).
//!
//! - **Figures** (`cpu`, `load`, `memory`, `disk:PATH`, `battery`,
//!   `uptime`) come from the session's daemon: the client asks for them
//!   only when a list holds such an item, gets a sample at the bar's
//!   interval, and ends the request when it leaves. A daemon that is older
//!   sends none: every figure then shows `–`, never this machine's figures
//!   in their place.
//! - **Commands** with `on = "session"` run on the session's machine, which
//!   runs them only when its own configuration defines them; their names
//!   go with the request for figures. Commands with `on = "here"` run on
//!   this machine, each on a thread of its own and never twice at once, at
//!   the command's interval. An attachment that is read-only, and another
//!   account's session, run none of either.
//! - **Time** items are drawn again at the next minute or second the
//!   format shows, as the model says ([`next_wake`]).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crabitty_config::status_bar::{BarCommand, BarItem};
use crabitty_core::Waker;
use crabitty_core::session::hoststat::command::{self, Output, RunError, Slot, Spec};
use crabitty_core::session::{CallRefused, HostFigures, StatsSpec};
use crabitty_core::shown_time::Zone;
use crabitty_core::status_bar::{
    BarFigures, BarInput, BarNeeds, BarSpec, next_wake, what_to_sample,
};

use super::link::ClientLink;

/// What runs a command: the figures crate's runner, or a test's.
pub type Runner = Arc<dyn Fn(&Spec, Duration) -> Result<Output, RunError> + Send + Sync>;

/// One command this machine runs (`on = "here"`).
struct Local {
    name: String,
    spec: Option<Spec>,
    interval: Duration,
    timeout: Duration,
    /// At most one run of it at a time.
    slot: Slot,
    /// When it runs next; `None` while the client runs no commands.
    due: Option<Instant>,
}

/// The status line's figures, times and commands.
pub struct Bar {
    spec: BarSpec,
    needs: BarNeeds,
    figures: BarFigures,
    commands: BTreeMap<String, String>,
    zone: Option<Arc<Zone>>,
    subscribed: bool,
    local: Vec<Local>,
    /// Lines of finished local runs, by name, for the client's thread.
    done: Arc<Mutex<Vec<(String, String)>>>,
    runner: Runner,
    waker: Option<Arc<dyn Waker>>,
    /// Runs started (tests).
    started: usize,
}

/// What a command entry runs: its words without a shell, else its line
/// through the system shell (`sh -c`, on Windows `cmd /C`) when `shell`
/// is set; `None` when it names nothing to run.
#[must_use]
pub fn command_spec(c: &BarCommand) -> Option<Spec> {
    if !c.argv.is_empty() {
        return Some(Spec::Argv(c.argv.clone()));
    }
    if c.shell {
        return c
            .command
            .clone()
            .filter(|l| !l.trim().is_empty())
            .map(Spec::Shell);
    }
    None
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Milliseconds since 1970 by this machine's clock.
#[must_use]
pub fn wall_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

impl Bar {
    /// The bar for `spec`, with times in `zone` (UTC, said so, when none).
    #[must_use]
    pub fn new(spec: BarSpec, zone: Option<Arc<Zone>>) -> Self {
        let needs = what_to_sample(&spec);
        let local = needs
            .local_commands()
            .map(|c| Local {
                name: c.name.clone(),
                spec: command_spec(c),
                interval: c.interval.as_std().max(Duration::from_secs(1)),
                timeout: c.timeout.as_std(),
                slot: Slot::new(),
                due: None,
            })
            .collect();
        Self {
            spec,
            needs,
            figures: BarFigures::Waiting,
            commands: BTreeMap::new(),
            zone,
            subscribed: false,
            local,
            done: Arc::new(Mutex::new(Vec::new())),
            runner: Arc::new(command::run),
            waker: None,
            started: 0,
        }
    }

    /// A bar for `spec` that takes over this one's zone, runner and waker
    /// (the config file changed). The command lines seen so far stay until
    /// their commands run again; the daemon's figures stay only when the
    /// new lists need the same ones. Call [`Bar::stop`] on this one first
    /// and [`Bar::start`] on the new one.
    #[must_use]
    pub fn renewed(&self, spec: BarSpec) -> Self {
        let mut b = Self::new(spec, self.zone.clone());
        b.runner = self.runner.clone();
        b.waker = self.waker.clone();
        b.started = self.started;
        b.commands = self.commands.clone();
        // A run still going reports to the new bar, and a command kept
        // under its name never runs twice at once across the change.
        b.done = self.done.clone();
        for l in &mut b.local {
            if let Some(old) = self.local.iter().find(|o| o.name == l.name) {
                l.slot = old.slot.clone();
            }
        }
        if b.needs == self.needs {
            b.figures = self.figures.clone();
        }
        b
    }

    /// The spec the line is drawn by.
    #[must_use]
    pub fn spec(&self) -> &BarSpec {
        &self.spec
    }

    /// Replaces the runner of local commands (tests).
    pub fn set_runner(&mut self, runner: Runner) {
        self.runner = runner;
    }

    /// What wakes the client's loop when a local run has finished.
    pub fn set_waker(&mut self, waker: Arc<dyn Waker>) {
        self.waker = Some(waker);
    }

    /// Whether the client asked the daemon for figures.
    #[must_use]
    pub fn subscribed(&self) -> bool {
        self.subscribed
    }

    /// Runs of local commands started so far (tests).
    #[must_use]
    pub fn runs_started(&self) -> usize {
        self.started
    }

    /// Starts what the lists need: the request for figures and the
    /// session's commands when a list holds such an item, and the local
    /// commands. `may_run` is false for a read-only attachment and for
    /// another account's session: no command of either kind runs then.
    pub fn start(&mut self, link: &dyn ClientLink, may_run: bool, now: Instant) {
        let session_commands = if may_run {
            self.needs.session_commands()
        } else {
            Vec::new()
        };
        let figures = self.needs.what.any() || !self.needs.disks.is_empty();
        if figures || !session_commands.is_empty() {
            let spec = StatsSpec {
                every_ms: u32::try_from(self.spec.interval.as_millis()).unwrap_or(u32::MAX),
                what: self.needs.what,
                disks: self.needs.disks.clone(),
                commands: session_commands,
            };
            match link.stats_subscribe(spec) {
                Ok(()) => self.subscribed = true,
                Err(CallRefused::Unsupported) => self.figures = BarFigures::OlderDaemon,
                Err(CallRefused::NotConnected) => {}
            }
        }
        for l in &mut self.local {
            l.due = may_run.then_some(now);
        }
    }

    /// Ends the request for figures and stops running commands (the
    /// client leaves).
    pub fn stop(&mut self, link: &dyn ClientLink) {
        if std::mem::take(&mut self.subscribed) {
            link.stats_unsubscribe();
        }
        for l in &mut self.local {
            l.due = None;
        }
    }

    /// A sample from the session's daemon.
    pub fn host_stats(&mut self, f: HostFigures) {
        self.figures = BarFigures::Sample(f.sample);
        for (name, line) in f.commands {
            self.commands.insert(name, line);
        }
    }

    /// Starts every local command that is due and not running yet.
    pub fn tick(&mut self, now: Instant) {
        for l in &mut self.local {
            let Some(due) = l.due else {
                continue;
            };
            if due > now {
                continue;
            }
            l.due = Some(now + l.interval);
            let Some(spec) = l.spec.clone() else {
                continue;
            };
            // Still running from the last time: this turn is skipped.
            let Some(taken) = l.slot.try_take() else {
                continue;
            };
            let (name, timeout) = (l.name.clone(), l.timeout);
            let (runner, done, waker) =
                (self.runner.clone(), self.done.clone(), self.waker.clone());
            let spawned = std::thread::Builder::new()
                .name("status-command".into())
                .spawn(move || {
                    let line = runner(&spec, timeout).map_or_else(|_| String::new(), |o| o.line);
                    drop(taken);
                    lock(&done).push((name, line));
                    if let Some(w) = waker {
                        w.wake();
                    }
                });
            if spawned.is_ok() {
                self.started += 1;
            }
        }
    }

    /// Takes in the lines of local runs that finished.
    pub fn poll(&mut self) {
        for (name, line) in std::mem::take(&mut *lock(&self.done)) {
            self.commands.insert(name, line);
        }
    }

    /// When the line must be drawn again at the latest: the next local
    /// run, and the next minute or second a time item shows.
    #[must_use]
    pub fn deadline(&self, now: Instant) -> Option<Instant> {
        let timed = self
            .spec
            .items()
            .any(|i| matches!(i, BarItem::Time | BarItem::Date));
        let clock = timed.then(|| now + next_wake(&self.spec, wall_ms()));
        self.local.iter().filter_map(|l| l.due).chain(clock).min()
    }

    /// Fills the figures, commands, time and zone of `input`.
    pub fn fill(&self, input: &mut BarInput, now_ms: u64) {
        input.figures = self.figures.clone();
        input.commands = self.commands.clone();
        input.now_ms = now_ms;
        input.zone = self.zone.clone();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::fake;
    use crabitty_config::status_bar::{CommandPlace, StatusBar};
    use crabitty_config::units;
    use crabitty_core::session::hoststat::command::End;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn bar_with(items: &[&str], commands: Vec<BarCommand>) -> BarSpec {
        let bar = StatusBar {
            right: items
                .iter()
                .map(|i| BarItem::parse(i).expect("item"))
                .collect(),
            command: commands,
            ..StatusBar::default()
        };
        BarSpec::for_terminal_client(&bar)
    }

    fn entry(
        name: &str,
        argv: &[&str],
        line: Option<&str>,
        shell: bool,
        on: CommandPlace,
    ) -> BarCommand {
        BarCommand {
            name: name.into(),
            argv: argv.iter().map(|a| (*a).to_owned()).collect(),
            command: line.map(str::to_owned),
            shell,
            interval: units::Duration::from_secs(10),
            timeout: units::Duration::from_secs(2),
            on,
        }
    }

    fn here(name: &str) -> BarCommand {
        entry(name, &["true"], None, false, CommandPlace::Here)
    }

    fn counting() -> (Runner, Arc<AtomicUsize>) {
        let n = Arc::new(AtomicUsize::new(0));
        let m = n.clone();
        let r: Runner = Arc::new(move |_: &Spec, _: Duration| {
            m.fetch_add(1, Ordering::SeqCst);
            Ok(Output {
                line: "42".into(),
                end: End::Exited(Some(0)),
                pid: 1,
            })
        });
        (r, n)
    }

    /// Broken, this shows the client asking the daemon for figures when
    /// no list holds a figure (a sampler thread for nothing), or not asking
    /// when one does, or keeping the request after it left.
    #[test]
    fn figures_are_asked_for_only_when_a_list_holds_one_and_dropped_on_leaving() {
        let (link, script) = fake::link();
        let now = Instant::now();
        let mut plain = Bar::new(BarSpec::for_terminal_client(&StatusBar::default()), None);
        plain.start(link.as_ref(), true, now);
        assert!(!plain.subscribed());
        assert!(script.lock().unwrap().stats.is_empty());

        script.lock().unwrap().stats_bit = true;
        let mut cpu = Bar::new(bar_with(&["cpu", "disk:/"], Vec::new()), None);
        cpu.start(link.as_ref(), true, now);
        assert!(cpu.subscribed());
        let asked = script.lock().unwrap().stats.clone();
        assert_eq!(asked.len(), 1);
        assert!(asked[0].what.cpu);
        assert_eq!(asked[0].disks, ["/"]);
        cpu.stop(link.as_ref());
        assert!(!cpu.subscribed());
        assert_eq!(script.lock().unwrap().unsubscribed, 1);
    }

    /// Broken, this shows a bar renewed for a changed config file losing
    /// the figures it still needs or the command lines it had, keeping
    /// figures it no longer asks for, running a kept command a second time
    /// while its first run goes on, or leaving the old request for figures
    /// in place.
    #[test]
    fn a_renewed_bar_keeps_what_still_applies() {
        let (link, script) = fake::link();
        script.lock().unwrap().stats_bit = true;
        let now = Instant::now();
        let mut old = Bar::new(bar_with(&["cpu", "cmd:near"], vec![here("near")]), None);
        old.start(link.as_ref(), true, now);
        old.host_stats(HostFigures {
            at_ms: 1,
            sample: crabitty_core::session::hoststat::Sample::default(),
            commands: Vec::new(),
        });
        lock(&old.done).push(("near".into(), "up".into()));
        old.poll();
        // A run of "near" is going on.
        let held = old.local[0].slot.try_take().expect("free");

        // Only the separator changes: the same figures are needed.
        let mut spec = bar_with(&["cpu", "cmd:near"], vec![here("near")]);
        spec.separator = " / ".into();
        old.stop(link.as_ref());
        let mut same = old.renewed(spec);
        same.start(link.as_ref(), true, now);
        assert_eq!(script.lock().unwrap().unsubscribed, 1);
        assert_eq!(script.lock().unwrap().stats.len(), 2, "asked again");
        let mut input = BarInput::default();
        same.fill(&mut input, 0);
        assert!(matches!(input.figures, BarFigures::Sample(_)));
        assert_eq!(input.commands.get("near").map(String::as_str), Some("up"));
        same.tick(now);
        assert_eq!(same.runs_started(), 0, "the first run still holds it");
        drop(held);
        same.tick(now + Duration::from_secs(60));
        assert_eq!(same.runs_started(), 1);

        // Memory instead of the processor: a figure not asked for before.
        same.stop(link.as_ref());
        let mut other = same.renewed(bar_with(&["memory"], Vec::new()));
        other.start(link.as_ref(), true, now);
        let mut input = BarInput::default();
        other.fill(&mut input, 0);
        assert_eq!(input.figures, BarFigures::Waiting);
        assert!(script.lock().unwrap().stats.last().unwrap().what.memory);
    }

    /// Broken, this shows an older daemon's bar falling back to nothing
    /// said, or to this machine's figures, instead of the older-daemon
    /// mark.
    #[test]
    fn an_older_daemon_shows_its_figures_as_missing() {
        let (link, script) = fake::link();
        script.lock().unwrap().stats_bit = false;
        let mut b = Bar::new(bar_with(&["memory"], Vec::new()), None);
        b.start(link.as_ref(), true, Instant::now());
        let mut input = BarInput::default();
        b.fill(&mut input, 0);
        assert_eq!(input.figures, BarFigures::OlderDaemon);
    }

    /// Broken, this shows a read-only attachment or another account's
    /// session running commands (local ones, or the session's through the
    /// request), or a local command run twice at once.
    #[test]
    fn commands_run_only_where_the_client_may_run_them() {
        let (link, script) = fake::link();
        script.lock().unwrap().stats_bit = true;
        let session_cmd = entry("far", &[], None, false, CommandPlace::Session);
        let spec = bar_with(&["cmd:near", "cmd:far"], vec![here("near"), session_cmd]);
        let now = Instant::now();

        let (runner, runs) = counting();
        let mut ro = Bar::new(spec.clone(), None);
        ro.set_runner(runner);
        ro.start(link.as_ref(), false, now);
        ro.tick(now + Duration::from_secs(60));
        assert_eq!(ro.runs_started(), 0);
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        // Without commands and without figures nothing is asked for.
        assert!(script.lock().unwrap().stats.is_empty());

        let (runner, _) = counting();
        let mut rw = Bar::new(spec, None);
        rw.set_runner(runner);
        rw.start(link.as_ref(), true, now);
        let asked = script.lock().unwrap().stats.clone();
        assert_eq!(
            asked.last().map(|s| s.commands.clone()),
            Some(vec!["far".to_owned()])
        );
        rw.tick(now);
        assert_eq!(rw.runs_started(), 1);
        // Not due again before its interval.
        rw.tick(now + Duration::from_millis(100));
        assert_eq!(rw.runs_started(), 1);
    }

    /// Broken, this shows a local command's line never reaching the line's
    /// input, or the daemon's figures and command lines lost.
    #[test]
    fn lines_and_samples_reach_the_input() {
        let mut b = Bar::new(bar_with(&["cmd:near"], vec![here("near")]), None);
        lock(&b.done).push(("near".into(), "up".into()));
        b.poll();
        b.host_stats(HostFigures {
            at_ms: 1,
            sample: crabitty_core::session::hoststat::Sample::default(),
            commands: vec![("far".into(), "ok".into())],
        });
        let mut input = BarInput::default();
        b.fill(&mut input, 5);
        assert_eq!(input.commands.get("near").map(String::as_str), Some("up"));
        assert_eq!(input.commands.get("far").map(String::as_str), Some("ok"));
        assert!(matches!(input.figures, BarFigures::Sample(_)));
        assert_eq!(input.now_ms, 5);
    }

    /// Broken, this shows a time item never redrawn (no deadline) or a
    /// line without one woken for nothing.
    #[test]
    fn only_time_items_and_commands_set_a_deadline() {
        let now = Instant::now();
        let plain = Bar::new(BarSpec::for_terminal_client(&StatusBar::default()), None);
        assert_eq!(plain.deadline(now), None);
        let timed = Bar::new(bar_with(&["time"], Vec::new()), None);
        let d = timed.deadline(now).expect("a time item wakes");
        assert!(d > now && d <= now + Duration::from_secs(2));
    }

    /// Broken, this shows an entry with a line but no shell run as words,
    /// or one with words run through a shell.
    #[test]
    fn a_command_runs_as_words_or_through_the_shell_only_when_asked() {
        assert_eq!(
            command_spec(&here("x")),
            Some(Spec::Argv(vec!["true".into()]))
        );
        let line = entry("y", &[], Some("date +%H"), true, CommandPlace::Here);
        assert_eq!(command_spec(&line), Some(Spec::Shell("date +%H".into())));
        let unshelled = entry("y", &[], Some("date +%H"), false, CommandPlace::Here);
        assert_eq!(command_spec(&unshelled), None);
    }
}
