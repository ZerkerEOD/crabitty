//! Daemon panes that can be handed to another daemon (spec 4.4; Linux,
//! macOS and Windows).
//!
//! A daemon that may be upgraded starts its panes here: the same program,
//! environment, engine and record ring as `panes::ConfigFactory`, built on
//! the core's local PTY pane (`crabitty_core::gated::start`), whose reads
//! and writes can be paused:
//!
//! - [`Live::quiesce`] stops reading and writing and waits until the
//!   parser has fed every chunk read before; from then on nothing is read
//!   from the PTY and the input not yet written is in [`Quiet`], in order.
//!   A snapshot taken then is exactly the engine the next daemon
//!   continues. [`Live::resume`] undoes it (a failed hand-over).
//! - a pane handed over is released ([`Live::handed`]): it never signals
//!   the program again, its threads end and it reports no exit, so the old
//!   daemon's shutdown ends nothing it gave away.
//!
//! The new daemon's panes are built by the same code over an adopted PTY
//! (`crabitty_pty::handover::adopt`), so they can be handed over again.
//! Input back-pressure is the connection reader's, as for every pane: the
//! bytes waiting for the program are counted in the pane itself
//! (`PaneInputHandle::queued`).
//!
//! On Windows every pane this factory starts is kept by a pane host
//! (`crabitty_pty::hosted::spawn_hosted`), so it can outlive this daemon;
//! where the pane host program is missing the pane is started in this
//! process as before and cannot be handed over. A pane handed to this
//! daemon arrives as a claim on its host (`Adopted::claim`), taken only
//! when an upgrade commits, or for a window's pane when the factory starts
//! it (`Adopted::take_claim`): until then the host is still the sender's.
//!
//! This module keeps what is the daemon's own: which pane is which
//! ([`Registry`]), the panes taken over ([`Adopted`]) and the factory.

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use crabitty_core::gated::start;
pub use crabitty_core::gated::{HandoverSource, Live, QUIESCE_WAIT, Quiet};
use crabitty_core::{Pane, PaneEvent, PaneLaunch, PaneOptions, PaneSource, Waker};
use crabitty_pty::{ExitStatus, WinSize};
use crabitty_session_proto::ids::{PaneId, SessionId};
use crabitty_vt_core::Terminal;
use crabitty_vt_core::config::EngineRole;

use crate::panes::{PaneFactory, SpawnRequest};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The panes of this daemon that can be handed over, by pane id.
#[derive(Debug, Default)]
pub struct Registry {
    panes: Mutex<HashMap<PaneId, Weak<Live>>>,
}

impl Registry {
    fn insert(&self, id: PaneId, l: &Arc<Live>) {
        let mut m = lock(&self.panes);
        m.retain(|_, w| w.strong_count() > 0);
        m.insert(id, Arc::downgrade(l));
    }

    /// The pane's live state, while it runs.
    #[must_use]
    pub fn get(&self, id: PaneId) -> Option<Arc<Live>> {
        lock(&self.panes).get(&id).and_then(Weak::upgrade)
    }
}

// ------------------------------------------------------------------ factory

/// A pane the new daemon took over, waiting for the actor to ask for it.
pub struct Adopted {
    /// The program's PTY (`None`: it had exited, or on Windows its claim
    /// is not taken yet).
    pub pty: Option<crabitty_pty::Pty>,
    /// Windows: the claim on the pane's host, taken by
    /// [`Adopted::take_claim`] when an upgrade commits, or for a window's
    /// pane when the factory starts it.
    #[cfg(windows)]
    pub claim: Option<crabitty_pty::handover::PtyHandover>,
    /// The pane could not be taken over after all (why): the factory
    /// refuses to start it, so it is not started and the sender keeps it.
    pub refused: Option<String>,
    /// The restored engine.
    pub terminal: Terminal,
    /// How it was started.
    pub launch: PaneLaunch,
    /// Input not yet written.
    pub pending: Vec<u8>,
    /// Its exit, when it had exited.
    pub exit: Option<ExitStatus>,
    /// PTY size.
    pub size: WinSize,
}

impl Adopted {
    /// Windows: takes the pane from its host with the claim that came with
    /// it (nothing to do without one). Afterwards the pane is this
    /// process's: its host ends it when this process lets it go unarmed.
    ///
    /// # Errors
    /// The host refused or could not be reached; the pane stays the
    /// sender's.
    #[cfg(windows)]
    pub fn take_claim(&mut self) -> Result<(), String> {
        if let Some(h) = self.claim.take() {
            self.pty = Some(adopt_pty(h).map_err(|e| e.to_string())?);
        }
        Ok(())
    }

    /// Ends the program (a pane nobody claimed after the take-over: its
    /// session did not come back, so no program is left without a reader).
    pub fn terminate(mut self) {
        if let Some(p) = self.pty.take() {
            p.control.terminate();
        }
    }
}

impl Drop for Adopted {
    fn drop(&mut self) {
        use crabitty_crypto::zeroize::Zeroize;
        self.pending.zeroize();
        // Dropped unclaimed (a hand-over that failed): the old daemon keeps
        // the program, so it is never signalled from here.
        if let Some(p) = &self.pty {
            p.control.release();
        }
    }
}

/// The factory of a daemon that may be upgraded: new panes as
/// `panes::ConfigFactory` starts them, but as panes that can be handed
/// over (the core's `gated::start`); panes taken over (by session and pane
/// id) from [`Adoptions`].
pub struct UpgradeFactory {
    startup: crabitty_core::Startup,
    inner: crate::panes::ConfigFactory,
    registry: Arc<Registry>,
    adopted: Arc<Mutex<HashMap<(SessionId, PaneId), Adopted>>>,
    /// Handed-over panes whose program had exited
    /// ([`PaneFactory::handed_exit`]).
    exited: Mutex<std::collections::HashSet<PaneId>>,
}

/// Panes waiting to be claimed by the actor's resurrection.
pub type Adoptions = Arc<Mutex<HashMap<(SessionId, PaneId), Adopted>>>;

impl UpgradeFactory {
    /// Over a loaded configuration.
    #[must_use]
    pub fn new(
        startup: crabitty_core::Startup,
        registry: Arc<Registry>,
        adopted: Adoptions,
    ) -> Self {
        Self {
            inner: crate::panes::ConfigFactory::new(startup.clone()),
            startup,
            registry,
            adopted,
            exited: Mutex::new(std::collections::HashSet::new()),
        }
    }

    fn spawn_new(&self, r: &SpawnRequest, waker: Arc<dyn Waker>) -> Result<Pane, String> {
        // As `panes::ConfigFactory::spawn`.
        let launch = crabitty_core::LaunchOptions {
            profile: r.launch.profile.clone(),
            working_directory: r.cwd.clone(),
            command: r
                .launch
                .argv
                .clone()
                .unwrap_or_default()
                .into_iter()
                .map(std::ffi::OsString::from)
                .collect(),
            ..crabitty_core::LaunchOptions::default()
        };
        let (profile, config, warning) = self.startup.launch_config(&launch);
        let mut pc = self.inner.command(&config, &launch, r.env.as_deref());
        crabitty_core::env::add_session_env(&mut pc.command, &r.session_env, r.pane.0);
        let program = PaneLaunch::program_name(&pc.command.program);
        let size = r.win_size();
        let mut engine = crate::panes::daemon_engine_config(
            &config,
            crabitty_vt_core::Size::new(size.cols, size.rows),
        );
        engine.role = EngineRole::Owner;
        let options = PaneOptions {
            command: pc.command,
            size,
            engine,
        };
        let spawn = crabitty_pty::SpawnOptions {
            command: options.command,
            size,
            conpty: crabitty_pty::ConptySource::Auto,
        };
        let (pty, hosted) = spawn_pty(&spawn).map_err(|e| e.to_string())?;
        let terminal = Terminal::new(options.engine);
        let (mut pane, live) = start(
            pty,
            terminal,
            waker,
            Some(r.ring),
            size,
            &r.prelude,
            Vec::new(),
        )
        .map_err(|e| e.to_string())?;
        if !hosted {
            // Windows, a pane started in this process: an upgrade refuses
            // to move it (`run::quiesce`) instead of giving it away as if
            // its program had ended.
            live.not_movable();
        }
        self.registry.insert(r.pane, &live);
        pane.set_launch(PaneLaunch {
            profile,
            integrated: pc.integrated,
            integration_error: pc.error.map(|e| e.to_string()),
            warning,
            program,
            jobs_token: pc.jobs_token,
        });
        Ok(pane)
    }

    fn spawn_adopted(
        &self,
        r: &SpawnRequest,
        mut a: Adopted,
        waker: Arc<dyn Waker>,
    ) -> Result<Pane, String> {
        if let Some(why) = a.refused.take() {
            return Err(why);
        }
        // Windows: a window's pane is claimed from its host only now, when
        // it is started (an upgrade took its claims at the commit already,
        // so this does nothing then). A refused claim leaves the pane with
        // the window, which the actor's answer names it to.
        #[cfg(windows)]
        if let Err(e) = a.take_claim() {
            return Err(format!("its pane host refused the claim: {e}"));
        }
        let launch = std::mem::take(&mut a.launch);
        let terminal = std::mem::replace(
            &mut a.terminal,
            Terminal::new(crabitty_vt_core::Config::default()),
        );
        let pending = std::mem::take(&mut a.pending);
        match a.pty.take() {
            Some(pty) => {
                let (mut pane, live) =
                    start(pty, terminal, waker, Some(r.ring), a.size, &[], pending)
                        .map_err(|e| e.to_string())?;
                self.registry.insert(r.pane, &live);
                pane.set_launch(launch);
                Ok(pane)
            }
            None => {
                // The program had exited: its last screen, held as the
                // actor's exit rules say.
                struct Gone;
                impl PaneSource for Gone {
                    fn write(&self, _: Vec<u8>) {}
                    fn resize(&self, _: WinSize) {}
                    fn terminate(&self) {}
                    fn engine_role(&self) -> EngineRole {
                        EngineRole::Owner
                    }
                }
                let (mut pane, mut input) = Pane::from_source_streamed(
                    terminal,
                    Arc::new(Gone) as Arc<dyn PaneSource>,
                    waker,
                    r.ring,
                );
                input.end_of_output();
                lock(&self.exited).insert(r.pane);
                input.post(PaneEvent::Exited(a.exit));
                pane.set_launch(launch);
                Ok(pane)
            }
        }
    }
}

impl PaneFactory for UpgradeFactory {
    fn spawn(&mut self, r: &SpawnRequest, waker: Arc<dyn Waker>) -> Result<Pane, String> {
        let adopted = lock(&self.adopted).remove(&(r.session, r.pane));
        match adopted {
            Some(a) => self.spawn_adopted(r, a, waker),
            None => self.spawn_new(r, waker),
        }
    }

    fn engine(&self, profile: Option<&str>, size: (u16, u16)) -> crabitty_vt_core::Config {
        self.inner.engine(profile, size)
    }

    fn handed_exit(&mut self, pane: PaneId) -> bool {
        lock(&self.exited).remove(&pane)
    }

    fn profiles(&self) -> Vec<crabitty_session_proto::msg::ProfileInfo> {
        self.inner.profiles()
    }

    fn monitor(&self, profile: Option<&str>) -> (bool, u32) {
        self.inner.monitor(profile)
    }
}

/// The engine configuration a taken-over pane is restored with: its
/// profile's, with the old engine's state-affecting parameters (6.5), as
/// the owner.
#[must_use]
pub fn restore_config(
    startup: &crabitty_core::Startup,
    profile: Option<&str>,
    size: (u16, u16),
    params: &crabitty_vt_core::EngineParams,
) -> crabitty_vt_core::Config {
    let launch = crabitty_core::LaunchOptions {
        profile: profile.map(str::to_owned),
        ..crabitty_core::LaunchOptions::default()
    };
    let (_, config, _) = startup.launch_config(&launch);
    let base = crabitty_core::apply::engine_config(
        &config,
        crabitty_vt_core::Size::new(size.0.max(1), size.1.max(1)),
    );
    let (mut c, _) = base.with_engine_params(params);
    c.role = EngineRole::Owner;
    c
}

/// Restores a pane's engine (spec 4.4): exactly when its conformance
/// revision is one this build continues; otherwise in display mode, then
/// `Terminal::resume_parsing`, so the screen and the parser tail are the
/// old engine's and later output is parsed by this one. Returns the
/// terminal and whether it went through display mode.
pub fn restore_engine(
    state: &crabitty_vt_core::snapshot::SavedState,
    config: crabitty_vt_core::Config,
) -> Result<(Terminal, bool), String> {
    use crabitty_vt_core::snapshot::{RestoreError, RestoreMode};
    match Terminal::restore_state(state, config.clone()) {
        Ok(t) => Ok((t, false)),
        Err(RestoreError::ConformanceRev(_)) => {
            let mut t = Terminal::restore_state_mode(state, config, RestoreMode::Display)
                .map_err(|e| format!("display-mode restore: {e:?}"))?;
            t.resume_parsing();
            Ok((t, true))
        }
        Err(e) => Err(format!("restore: {e:?}")),
    }
}

/// Starts a pane's program, and says whether another process can take it
/// over: on Windows kept by a pane host when the host program is there
/// and starts the pane (so the pane can be handed over), else in this
/// process (`false`); elsewhere as `crabitty_pty::spawn` (always `true`).
/// A pane host that is there but fails must not keep a session from
/// starting: the pane is started here then, the daemon's log says why, and
/// that pane does not outlive this daemon. A failed hosted start leaves
/// nothing running: the host ends its program when it ends.
///
/// The host program is looked for here, not by
/// `crabitty_pty::hosted::spawn_hosted`: that one starts the pane in this
/// process when there is no host program, and its result does not say so.
fn spawn_pty(
    o: &crabitty_pty::SpawnOptions,
) -> Result<(crabitty_pty::Pty, bool), crabitty_pty::PtyError> {
    #[cfg(windows)]
    {
        use crabitty_pty::hosted;
        let off = std::env::var_os(hosted::host_switch_variable())
            .is_some_and(|v| v.eq_ignore_ascii_case("off"));
        let Some(host) = (!off).then(hosted::host_program).flatten() else {
            if !off {
                static SAID: std::sync::Once = std::sync::Once::new();
                SAID.call_once(|| {
                    eprintln!(
                        "{}: the pane host program is not beside the daemon; panes run in the daemon, end with it and cannot move to a new daemon",
                        crabitty_brand::SESSION_BINARY_NAME
                    );
                });
            }
            return crabitty_pty::spawn(o).map(|p| (p, false));
        };
        match hosted::spawn_hosted_at(o, &host) {
            Ok(p) => Ok((p, true)),
            Err(e) => {
                eprintln!(
                    "{}: the pane host did not start a pane ({e}); the pane runs in the daemon and ends with it",
                    crabitty_brand::SESSION_BINARY_NAME
                );
                crabitty_pty::spawn(o).map(|p| (p, false))
            }
        }
    }
    #[cfg(not(windows))]
    {
        crabitty_pty::spawn(o).map(|p| (p, true))
    }
}

/// Adopts a handed PTY (`fds`), restoring nothing else.
pub fn adopt_pty(h: crabitty_pty::handover::PtyHandover) -> io::Result<crabitty_pty::Pty> {
    crabitty_pty::handover::adopt(h).map_err(|e| io::Error::other(e.to_string()))
}
