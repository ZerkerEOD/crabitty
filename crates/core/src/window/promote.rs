//! Window hand-over, the window's side: a plain window gives its running
//! programs to the local session daemon and becomes a session.
//!
//! The transfer runs on its own thread (connecting, waiting for the panes
//! to come to rest and saving long histories all take time); the window
//! stays responsive and learns of the outcome on its next wake. Rules the
//! code below keeps:
//!
//! - **One reader.** A pane is read either here or by the daemon. Panes
//!   are resumed only when the daemon holds nothing: it said so, it has no
//!   such session, or its process has ended.
//! - **All or nothing.** Until the end of the transfer is sent, any
//!   failure or a cancel leaves the window exactly as it was.
//! - **No signal.** A pane the daemon took is released, never terminated.
//!   A window that goes away while the outcome is unknown releases its
//!   panes too: the programs then end only if nobody else holds their
//!   terminals.
//! - **Typed keys are kept.** From the start of a transfer every byte for
//!   a pane's program waits in the pane's hold and is delivered once, in
//!   order: to the local pane if the window keeps it, to the session's
//!   pane once the window shows it.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Mutex;

use super::{PaneState, TerminalWindow};
use crate::pane::lock;

/// Most names tried when the daemon answers that a name is taken.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub const NAME_TRIES: u32 = 64;

/// The longest session name.
const NAME_MAX: usize = 64;

/// Names of this process's windows.
static NAMES: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// Whether `name` follows the session name rule: 1 to 64 characters of
/// letters, digits, `.`, `_` and `-`.
#[must_use]
pub fn valid_name(name: &str) -> bool {
    (1..=NAME_MAX).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// The name a new window of `profile` gets now, without taking it: what
/// its first pane carries in `<P>_WINDOW` when it starts before the window
/// exists ([`crate::Startup::spawn_pane`]). The window takes the same name
/// when it is made right after, on the same thread.
pub(crate) fn next_window_name(profile: Option<&str>) -> String {
    let stem = stem(profile);
    let names = lock(&NAMES);
    let mut n = 1u32;
    loop {
        let name = format!("{stem}-{n}");
        if !names.contains(&name) {
            return name;
        }
        n = n.saturating_add(1);
    }
}

/// A profile's name as the start of a window name.
fn stem(profile: Option<&str>) -> String {
    let s: String = profile
        .unwrap_or("default")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .take(48)
        .collect();
    let s = s.trim_matches('-');
    if s.is_empty() || s.starts_with('.') {
        "default".to_owned()
    } else {
        s.to_owned()
    }
}

/// The longest name taken from a folder.
const FOLDER_NAME_MAX: usize = 48;

/// A session name from the last part of `folder`: every character
/// outside the name rule becomes `-`, runs of `-` become one, leading `.`
/// and `-` and trailing `-` go, and at most 48 bytes stay. `None` for no
/// last part, the home folder, `/`, or nothing left. A folder is what a
/// program reported: its text goes nowhere but through this cutting.
#[must_use]
pub(super) fn folder_name(folder: &Path, home: Option<&Path>) -> Option<String> {
    if home.is_some_and(|h| h.components().eq(folder.components())) {
        return None;
    }
    let last = folder.file_name()?.to_string_lossy();
    let mut out = String::new();
    for c in last.chars() {
        let c = if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
            c
        } else {
            '-'
        };
        if !(c == '-' && out.ends_with('-')) {
            out.push(c);
        }
    }
    let cut = out.trim_start_matches(['.', '-']);
    let cut = &cut[..cut.len().min(FOLDER_NAME_MAX)];
    let cut = cut.trim_end_matches('-');
    (!cut.is_empty()).then(|| cut.to_owned())
}

/// `name`, or the first name after it that no other window of this
/// process has (`own` is the asking window's own name, which is free for
/// it).
pub(super) fn free_name(name: &str, own: &str) -> String {
    let names = lock(&NAMES);
    let mut name = name.to_owned();
    for _ in 0..FREE_NAME_TRIES {
        if name == own || !names.contains(&name) {
            break;
        }
        name = name_after(&name);
    }
    name
}

/// Most counters tried for a name another window of this process has.
const FREE_NAME_TRIES: u32 = 1024;

/// The name after `name`: its counter plus one (`work-3` after `work-2`,
/// `work-2` after `work`).
fn name_after(name: &str) -> String {
    let (stem, n) = match name.rsplit_once('-') {
        Some((s, n)) if !s.is_empty() => match n.parse::<u32>() {
            Ok(n) => (s, n),
            Err(_) => (name, 1),
        },
        _ => (name, 1),
    };
    let tail = format!("-{}", n.saturating_add(1));
    let keep = NAME_MAX.saturating_sub(tail.len()).min(stem.len());
    format!("{}{tail}", &stem[..keep])
}

/// A window's name: unique among this process's windows while it lives.
/// The flag: the person gave it ([`TerminalWindow::set_window_name`]),
/// so a hand-over keeps it instead of naming the session after a folder.
#[derive(Debug)]
pub(super) struct WindowName(String, bool);

impl WindowName {
    /// The first free `<profile>-<counter>`.
    pub(super) fn new(profile: Option<&str>) -> Self {
        let stem = stem(profile);
        let mut names = lock(&NAMES);
        let mut n = 1u32;
        loop {
            let name = format!("{stem}-{n}");
            if names.insert(name.clone()) {
                return Self(name, false);
            }
            n = n.saturating_add(1);
        }
    }

    fn set(&mut self, name: &str) -> bool {
        if name == self.0 {
            return true;
        }
        if !valid_name(name) {
            return false;
        }
        let mut names = lock(&NAMES);
        if !names.insert(name.to_owned()) {
            return false;
        }
        names.remove(&self.0);
        name.clone_into(&mut self.0);
        true
    }

    /// Like [`WindowName::set`], but the name the window had stays taken
    /// (`Ok(Some)`), so that no other window gets it before
    /// [`WindowName::take_back`] or before the kept name is dropped.
    /// `Err`, and no change, where `set` says `false`.
    pub(super) fn set_keeping(&mut self, name: &str) -> Result<Option<KeptName>, ()> {
        if name == self.0 {
            return Ok(None);
        }
        if !valid_name(name) || !lock(&NAMES).insert(name.to_owned()) {
            return Err(());
        }
        Ok(Some(KeptName(std::mem::replace(
            &mut self.0,
            name.to_owned(),
        ))))
    }

    /// The window has the kept name again; the one it had meanwhile is
    /// free.
    pub(super) fn take_back(&mut self, mut kept: KeptName) {
        lock(&NAMES).remove(&self.0);
        self.0 = std::mem::take(&mut kept.0);
    }
}

/// A name a window gave up for the time of a hand-over under another
/// name: taken until this is dropped.
pub(super) struct KeptName(String);

impl Drop for KeptName {
    fn drop(&mut self) {
        if !self.0.is_empty() {
            lock(&NAMES).remove(&self.0);
        }
    }
}

impl Drop for WindowName {
    fn drop(&mut self) {
        lock(&NAMES).remove(&self.0);
    }
}

/// Bytes that may be a password being typed: wiped when dropped and when
/// the buffer moves.
#[derive(Default)]
pub(super) struct Wiped(Vec<u8>);

impl Wiped {
    fn push(&mut self, mut bytes: Vec<u8>) {
        if self.0.len() + bytes.len() > self.0.capacity() {
            // Grown by hand: a reallocation would leave the old store
            // behind unwiped.
            let mut next = Vec::with_capacity((self.0.len() + bytes.len()).max(256) * 2);
            next.extend_from_slice(&self.0);
            wipe(&mut self.0);
            self.0 = next;
        }
        self.0.extend_from_slice(&bytes);
        wipe(&mut bytes);
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn take(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.0)
    }
}

/// Wipes the whole store, spare room included, and leaves it empty.
fn wipe(bytes: &mut Vec<u8>) {
    zeroize::Zeroize::zeroize(bytes);
}

impl Drop for Wiped {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

impl PaneState {
    /// Queues input for the pane's program, or keeps it while a hand-over
    /// holds the window's input.
    pub(super) fn write(&self, bytes: Vec<u8>) {
        let mut hold = lock(&self.hold);
        match hold.as_mut() {
            Some(h) => h.push(bytes),
            None => {
                drop(hold);
                self.pane.write(bytes);
            }
        }
    }

    /// From now on input is kept.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn hold_input(&self) {
        lock(&self.hold).get_or_insert_with(Wiped::default);
    }

    /// Ends the hold: what was kept goes to the pane the state has now.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn release_input(&self) {
        let held = lock(&self.hold).take();
        if let Some(mut h) = held {
            let bytes = h.take();
            if !bytes.is_empty() {
                self.pane.write(bytes);
            }
        }
    }

    /// Ends the hold and wipes what was kept.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn drop_input(&self) {
        lock(&self.hold).take();
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn holds_input(&self) -> bool {
        lock(&self.hold).as_ref().is_some_and(|h| !h.0.is_empty())
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn holding(&self) -> bool {
        lock(&self.hold).is_some()
    }
}

/// What happens to the window once the daemon runs the session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Then {
    /// The window closes (`session_detach`).
    Close,
    /// The window shows the session (`session_promote`).
    Keep,
    /// Only this pane or tab went to the session: it leaves the window,
    /// which stays plain with the rest (`detach_pane`, `detach_tab`).
    Part(Part),
}

/// The pane or the tab of a plain window that a hand-over takes alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Part {
    /// One pane (its tab keeps the others).
    Pane(crate::layout::PaneId),
    /// One tab with its panes.
    Tab(crate::layout::TabId),
}

/// The banner while one pane or one tab is handed over.
pub(super) const PART_DETACHING: &str = "Detaching\u{2026}";

impl TerminalWindow {
    /// The folder of `pane`'s program as the window knows it: what the
    /// shell reported (on this machine only) or, for a local program, the
    /// program's own folder.
    pub(super) fn folder_of(&self, pane: crate::layout::PaneId) -> Option<std::path::PathBuf> {
        let st = self.panes.get(&pane)?;
        let ours = super::actions::local_host_name().unwrap_or_default();
        st.cwd
            .as_ref()
            .and_then(|wd| crate::integration::validated_cwd(wd, &ours))
            .or_else(|| st.pane.process_cwd().filter(|p| p.is_dir()))
    }

    /// The name a pane or a tab that leaves as a session of its own is
    /// given: its folder's last part cut to the name rule
    /// ([`folder_name`]); `None` when the folder gives none (the daemon
    /// then picks a name).
    pub(super) fn part_session_name(&self, pane: crate::layout::PaneId) -> Option<String> {
        let folder = self.folder_of(pane)?;
        let home = super::actions::home_dir();
        folder_name(&folder, home.as_deref())
    }
}

impl TerminalWindow {
    /// The window's name: `<profile>-<counter>` from when it opened, or
    /// what [`TerminalWindow::set_window_name`] gave it. It names the
    /// session the window becomes.
    #[must_use]
    pub fn window_name(&self) -> &str {
        &self.name.0
    }

    /// Renames the window. `false` (and no change) for a name that breaks
    /// the session name rule ([`valid_name`]) or that another window of
    /// this process has. The name is the person's from then on: a
    /// hand-over started from the window keeps it.
    pub fn set_window_name(&mut self, name: &str) -> bool {
        let renamed = self.name.set(name);
        self.name.1 |= renamed;
        if renamed {
            // The person's own change shows at once: the label keeps no
            // room for the old name (`calm`).
            self.calm.slots.forget(&crate::calm::PillKey::Label);
        }
        self.record_sync();
        renamed
    }

    /// Gives the window the name a restored record had, as
    /// [`set_window_name`](Self::set_window_name) but not as the
    /// person's: a later hand-over may still name the session after the
    /// folder.
    pub(super) fn restore_window_name(&mut self, name: &str) -> bool {
        let renamed = self.name.set(name);
        self.record_sync();
        renamed
    }

    /// The name a hand-over started from the window gives the session:
    /// the last part of the active pane's folder cut to the name rule
    /// ([`folder_name`]), moved on past the names of this process's
    /// other windows; the window's own name when the person gave it one
    /// or the folder gives none.
    #[must_use]
    pub fn proposed_session_name(&self) -> String {
        let own = self.window_name();
        if self.name.1 {
            return own.to_owned();
        }
        let folder =
            self.inherited_cwd(crabitty_config::model::NewWorkingDirectory::Inherit, false);
        let home = super::actions::home_dir();
        // The home folder under another spelling is still the home folder:
        // a program reports the real path, and the home may be reached
        // through a link (on macOS `/var` is one into `/private`).
        let home = match (&folder, home) {
            (Some(f), Some(h))
                if !h.components().eq(f.components())
                    && std::fs::canonicalize(f)
                        .ok()
                        .zip(std::fs::canonicalize(&h).ok())
                        .is_some_and(|(a, b)| a == b) =>
            {
                Some(f.clone())
            }
            (_, h) => h,
        };
        match folder.and_then(|f| folder_name(&f, home.as_deref())) {
            Some(name) => free_name(&name, own),
            None => own.to_owned(),
        }
    }

    /// Names the window after its first pane's profile.
    pub(super) fn name_after_profile(&mut self, profile: Option<&str>) {
        if profile.is_some() {
            self.name = WindowName::new(profile);
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
impl TerminalWindow {
    /// `session_detach` and `session_promote` in a plain window.
    pub(super) fn handover_start(
        &mut self,
        host: &mut dyn crate::Host,
        then: Then,
    ) -> Result<(), crate::action::ActionError> {
        self.handover_start_named(host, then, None)
    }

    /// A hand-over under `name` (never here).
    pub(super) fn handover_start_named(
        &mut self,
        _host: &mut dyn crate::Host,
        _then: Then,
        _name: Option<String>,
    ) -> Result<(), crate::action::ActionError> {
        Err(crate::action::ActionError::Unavailable(
            if self.session.is_some() {
                "this window already shows a session"
            } else {
                super::reach::NOT_ON_THIS_SYSTEM
            },
        ))
    }

    /// Whether a hand-over holds the window (never here).
    pub(super) fn handover_busy(&self) -> bool {
        false
    }

    /// Nothing to stop here.
    pub(super) fn handover_before_close(&mut self) {}

    /// Whether this window could be handed to the session daemon (never
    /// here).
    pub(super) fn handover_possible(&self) -> bool {
        false
    }

    /// Whether a hand-over could start now (never here).
    pub(super) fn handover_ready(&self) -> bool {
        false
    }

    /// Whether a transfer runs (never here).
    pub(super) fn handover_transfers(&self) -> bool {
        false
    }

    /// Whether a hand-over is under way in any phase (never here).
    pub(super) fn handover_holds(&self) -> bool {
        false
    }

    /// Nothing runs that a close request could wait for.
    pub(super) fn handover_then_close(&mut self, _host: &mut dyn crate::Host) -> bool {
        false
    }

    /// Why one pane or tab cannot be handed over (always, here).
    pub(super) fn handover_part_refusal(&self, _part: Part) -> Option<&'static str> {
        Some(super::reach::NOT_ON_THIS_SYSTEM)
    }

    /// A hand-over of one pane or tab (never here).
    pub(super) fn handover_start_part(
        &mut self,
        _host: &mut dyn crate::Host,
        _part: Part,
        _name: Option<String>,
    ) -> Result<(), crate::action::ActionError> {
        Err(crate::action::ActionError::Unavailable(
            super::reach::NOT_ON_THIS_SYSTEM,
        ))
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(super) use transfer::Promote;

/// The hand-over itself: the transfer thread and what the window does
/// with its outcome. The same on Linux, macOS and Windows; what names a
/// pane's program for the daemon is the pane's (`Quiet::fds`).
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(super) mod transfer {
    use std::collections::{HashMap, HashSet};
    use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use crabitty_session_proto::ids as wire;
    use crabitty_session_proto::intent::SizePolicy;
    use crabitty_session_proto::layout::{ExitDoc, PaneFacts};
    use crabitty_vt_core::snapshot::SaveOptions;

    use super::{NAME_TRIES, NAMES, Then, name_after};
    use crate::action::ActionError;
    use crate::layout::{PaneId, TabId};
    use crate::pane::gated::{HandoverHandle, Quiet};
    use crate::pane::lock;
    use crate::session::handover::{
        Bound, HandoverChannel, HandoverConnector, HandoverError, PaneOffer, PaneStart, Query,
        Refusal, Reserve, Reserved,
    };
    use crate::session_layout::{SessionLayout, WireIds};
    use crate::window::reach::HandoverReport;
    use crate::window::{Banner, BannerKind, TerminalWindow};
    use crate::{Host, Waker};

    /// How often the daemon is asked about a hand-over whose end was not
    /// heard.
    const ASK_EVERY: Duration = Duration::from_secs(2);
    /// How often the endpoint is asked once the daemon's process is gone,
    /// and how long between two such questions.
    const ASKS_AFTER_EXIT: u32 = 2;
    const ASK_AFTER_EXIT_EVERY: Duration = Duration::from_millis(500);
    pub(in crate::window) const NOT_TAKEN: &str =
        "The session daemon did not take the session. The window is as it was.";

    /// How long a closing window waits for the session's panes so that
    /// typed keys reach them.
    const CLOSE_WAIT: Duration = Duration::from_secs(10);

    pub(in crate::window) const DETACHING: &str =
        "Detaching… To stop, choose Detach This Window again.";
    pub(in crate::window) const PROMOTING: &str =
        "Making this window a session… To stop, choose Make This Window a Session again.";
    pub(in crate::window) const STOPPING: &str = "Stopping…";
    pub(in crate::window) const UNKNOWN: &str = "The session daemon has not answered. The panes are paused \
        until it is known whether the session exists.";
    pub(in crate::window) const STOPPED: &str = "Stopped. The window is as it was.";
    pub(in crate::window) const STOPPED_FIRST: &str = "The session daemon stopped before it took the \
        session. The window is as it was.";
    /// A Windows pane that was started without the pane host program.
    pub(in crate::window) const NO_HOST: &str = "a pane of this window was started without the \
        program that keeps panes for sessions, so it cannot move to a session";
    /// [`NO_HOST`] found once the transfer runs, as the window's banner.
    #[cfg(windows)]
    const NO_HOST_STAYED: &str = "A pane of this window was started without the program that \
        keeps panes for sessions, so it cannot move to a session. The window is as it was.";

    /// How far the transfer is. Its lock orders the worker's last steps
    /// against a cancel and against the window going away.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Stage {
        /// Nothing is final: a failure or a cancel resumes every pane.
        Before,
        /// The user or the closing window asked to stop.
        Cancelled,
        /// The end was sent: only the daemon's answer decides.
        Committed,
        /// The panes were released or resumed.
        Done,
        /// The window went away after the end was sent: its panes were
        /// released, the worker touches nothing.
        Gone,
    }

    struct Shared {
        stage: Mutex<Stage>,
        handles: Vec<HandoverHandle>,
    }

    /// The window's part of the state.
    enum Phase {
        /// The worker runs.
        Transfer,
        /// The end was sent and no answer came.
        Unknown,
        /// The window is attached to the session and waits for its panes.
        Binding {
            /// Reserved pane id to the window's pane before the session's
            /// first layout.
            wire: HashMap<u64, PaneId>,
            /// The session's layout arrived and the panes were re-keyed.
            laid_out: bool,
            /// Panes that still show their last local frame.
            waiting: HashSet<PaneId>,
            /// A closing window gives up then.
            deadline: Option<Instant>,
        },
    }

    enum Event {
        /// The end was sent and the answer did not come.
        Unknown,
        Done(Outcome),
    }

    enum Outcome {
        /// The daemon holds nothing and every pane reads again.
        Local { why: String },
        /// The daemon runs the session.
        Bound {
            name: String,
            /// The window's panes and their reserved ids.
            ids: Vec<(PaneId, u64)>,
            /// Panes the daemon could not start: resumed, still the
            /// window's.
            not_started: Vec<PaneId>,
        },
    }

    /// A hand-over in progress.
    pub(in crate::window) struct Promote {
        then: Then,
        shared: Arc<Shared>,
        rx: Receiver<Event>,
        connector: Arc<dyn HandoverConnector>,
        phase: Phase,
        /// Who asked from outside the window (`reach`) and waits for the
        /// outcome.
        report: Option<Report>,
        /// A close request came while one pane or tab was being handed
        /// over: once that is settled the window is asked to close again.
        reclose: bool,
    }

    /// Where a hand-over asked for from outside the window reports.
    struct Report {
        tx: Sender<HandoverReport>,
        /// The window's name before the request renamed it: a hand-over
        /// that fails gives it back.
        name_before: Option<super::KeptName>,
    }

    impl Drop for Promote {
        /// The window stops caring (it finished, or it is going away with
        /// its panes): before the end was sent the worker gives up and the
        /// panes are the window's to end; after it, with no answer yet, the
        /// panes are released so that nothing here signals a program the
        /// daemon may run.
        fn drop(&mut self) {
            let mut stage = lock(&self.shared.stage);
            match *stage {
                Stage::Before => *stage = Stage::Cancelled,
                Stage::Committed => {
                    for h in &self.shared.handles {
                        h.handed();
                    }
                    *stage = Stage::Gone;
                }
                Stage::Cancelled | Stage::Done | Stage::Gone => {}
            }
        }
    }

    struct JobPane {
        id: PaneId,
        handle: HandoverHandle,
        facts: PaneFacts,
        start: PaneStart,
        /// A command mark had come on its connection, if it is one.
        marked: bool,
    }

    struct Job {
        connector: Arc<dyn HandoverConnector>,
        shared: Arc<Shared>,
        name: String,
        cols: u16,
        rows: u16,
        layout: SessionLayout,
        tabs: Vec<TabId>,
        in_tabs: u32,
        parked: u32,
        panes: Vec<JobPane>,
        tx: Sender<Event>,
        waker: Arc<dyn Waker>,
    }

    /// The window's ids as the reserved ones.
    struct ReservedIds {
        panes: HashMap<PaneId, u64>,
        tabs: HashMap<TabId, u64>,
        first_tab: u64,
    }

    impl WireIds for ReservedIds {
        fn pane(&mut self, w: u64) -> PaneId {
            self.panes
                .iter()
                .find_map(|(p, id)| (*id == w).then_some(*p))
                .unwrap_or_else(PaneId::next)
        }
        fn tab(&mut self, w: u64) -> TabId {
            self.tabs
                .iter()
                .find_map(|(t, id)| (*id == w).then_some(*t))
                .unwrap_or_else(TabId::next)
        }
        fn wire_pane(&self, p: PaneId) -> u64 {
            self.panes.get(&p).copied().unwrap_or(0)
        }
        fn wire_tab(&self, t: TabId) -> u64 {
            // A parked pane may remember a tab that has closed.
            self.tabs.get(&t).copied().unwrap_or(self.first_tab)
        }
    }

    impl Job {
        fn cancelled(&self) -> bool {
            *lock(&self.shared.stage) != Stage::Before
        }

        fn resume_all(&self) {
            for p in &self.panes {
                p.handle.resume();
            }
        }

        /// Reserves under the window's name, or under the next free one
        /// when the daemon has a session of that name: the daemon picks
        /// it, as it does for a new window's session, so two windows
        /// handed over at once never ask for the same name. A daemon that
        /// cannot pick refuses a taken name, and the next one is asked
        /// for here, as before.
        fn reserve(
            &self,
            ch: &mut dyn HandoverChannel,
        ) -> Result<(String, Reserved), HandoverError> {
            let mut name = self.name.clone();
            let mut last = None;
            for _ in 0..NAME_TRIES {
                let r = Reserve {
                    name: name.clone(),
                    cols: self.cols,
                    rows: self.rows,
                    tabs: u32::try_from(self.tabs.len()).unwrap_or(u32::MAX),
                    panes: self.in_tabs,
                    parked: self.parked,
                    free_name: true,
                };
                match ch.reserve(&r) {
                    Ok(ids) => {
                        let held = ids.name.clone().unwrap_or(name);
                        return Ok((held, ids));
                    }
                    Err(
                        e @ HandoverError::Refused {
                            reason: Refusal::NameTaken,
                            ..
                        },
                    ) => last = Some(e),
                    Err(e) => return Err(e),
                }
                // Not a name another window of this process has.
                loop {
                    name = name_after(&name);
                    if !lock(&NAMES).contains(&name) {
                        break;
                    }
                }
            }
            Err(last.unwrap_or_else(|| HandoverError::Failed("no free session name".into())))
        }

        /// Every step before the end. On an error the caller resumes.
        fn offer(&self, ch: &mut dyn HandoverChannel) -> Result<(String, Reserved), HandoverError> {
            let stopped = || HandoverError::Failed(STOPPED.into());
            let (name, ids) = self.reserve(ch)?;
            if ids.tab_ids.len() != self.tabs.len() || ids.pane_ids.len() != self.panes.len() {
                return Err(HandoverError::Failed(
                    "The session daemon reserved the wrong number of panes.".into(),
                ));
            }
            if self.cancelled() {
                return Err(stopped());
            }
            // Every pane comes to rest, parked ones included.
            let mut quiets: Vec<Quiet> = Vec::with_capacity(self.panes.len());
            for p in &self.panes {
                let q = p.handle.quiesce().map_err(|e| {
                    HandoverError::Failed(format!("A pane could not be paused: {e}."))
                })?;
                // Windows: a pane whose program runs in this process (no
                // pane host) comes to rest with nothing to give. It is never
                // sent as a pane whose program ended: the window would end
                // it once the daemon took the session.
                #[cfg(windows)]
                if q.fds.is_none() && q.exit.is_none() && p.handle.exit().is_none() {
                    return Err(HandoverError::Failed(NO_HOST_STAYED.into()));
                }
                quiets.push(q);
            }
            let map = ReservedIds {
                panes: self
                    .panes
                    .iter()
                    .zip(&ids.pane_ids)
                    .map(|(p, id)| (p.id, *id))
                    .collect(),
                tabs: self
                    .tabs
                    .iter()
                    .copied()
                    .zip(ids.tab_ids.iter().copied())
                    .collect(),
                first_tab: ids.tab_ids.first().copied().unwrap_or(0),
            };
            let facts: HashMap<PaneId, PaneFacts> = self
                .panes
                .iter()
                .zip(&quiets)
                .map(|(p, q)| {
                    let mut f = p.facts.clone();
                    f.exited = if q.fds.is_some() {
                        None
                    } else {
                        Some(q.exit.map_or(
                            ExitDoc {
                                code: None,
                                signal: None,
                            },
                            |s| ExitDoc {
                                code: s.code,
                                signal: s.signal,
                            },
                        ))
                    };
                    (p.id, f)
                })
                .collect();
            let mut doc = self.layout.to_doc(&map, &|p| {
                facts
                    .get(&p)
                    .cloned()
                    .unwrap_or_else(|| blank_facts(None, "", false))
            });
            doc.rev = 1;
            doc.session = wire::SessionId(ids.session);
            doc.name.clone_from(&name);
            doc.cols = self.cols;
            doc.rows = self.rows;
            doc.policy = SizePolicy::default();
            let starts = self
                .panes
                .iter()
                .zip(&ids.pane_ids)
                .map(|(p, id)| PaneStart {
                    pane: *id,
                    ..p.start.clone()
                })
                .collect();
            ch.send_session(doc, starts)?;
            let options = SaveOptions { history_rows: None };
            for ((p, id), quiet) in self.panes.iter().zip(&ids.pane_ids).zip(quiets) {
                if self.cancelled() {
                    return Err(stopped());
                }
                let (state, params, seq) = p.handle.snapshot(&options);
                ch.send_pane(&PaneOffer {
                    session: ids.session,
                    pane: *id,
                    size: p.handle.size(),
                    launch: p.handle.launch(),
                    quiet: &quiet,
                    state: &state,
                    params: &params,
                    seq,
                    marked: p.marked,
                })?;
                // `quiet` ends here: its copies of the descriptors close.
            }
            Ok((name, ids))
        }

        /// The daemon answered: the panes are released or resumed. `None`
        /// when the window went away meanwhile.
        fn settle(
            &self,
            name: String,
            ids: &Reserved,
            bound: Result<Bound, String>,
        ) -> Option<Outcome> {
            let mut stage = lock(&self.shared.stage);
            if *stage == Stage::Gone {
                return None;
            }
            *stage = Stage::Done;
            match bound {
                Err(why) => {
                    self.resume_all();
                    Some(Outcome::Local { why })
                }
                Ok(b) => {
                    let mut not_started = Vec::new();
                    for (p, id) in self.panes.iter().zip(&ids.pane_ids) {
                        if b.not_started.contains(id) {
                            p.handle.resume();
                            not_started.push(p.id);
                        } else {
                            // Quiesced by this thread: it cannot fail.
                            let _ = p.handle.release();
                        }
                    }
                    Some(Outcome::Bound {
                        name,
                        ids: self
                            .panes
                            .iter()
                            .zip(&ids.pane_ids)
                            .map(|(p, id)| (p.id, *id))
                            .collect(),
                        not_started,
                    })
                }
            }
        }

        /// The end was sent and no answer came: asks until the daemon says
        /// whether it runs the session, or its process is gone. Only the
        /// two plain answers decide: a question that fails, whatever the
        /// failure says, leaves the outcome open.
        fn ask(&self, ch: &mut dyn HandoverChannel, session: u64) -> Result<Bound, String> {
            loop {
                if *lock(&self.shared.stage) == Stage::Gone {
                    return Err(String::new());
                }
                match ch.query(session) {
                    Ok(Query::Bound(b)) => return Ok(b),
                    Ok(Query::Unknown) => return Err(NOT_TAKEN.into()),
                    Err(_) => {}
                }
                if ch.daemon_exited(ASK_EVERY) {
                    return self.ask_after_exit(ch, session);
                }
            }
        }

        /// The process that was asked is gone. An update of the daemon may
        /// have put another in its place that runs the session, so the
        /// endpoint is asked again before the window reads.
        fn ask_after_exit(
            &self,
            ch: &mut dyn HandoverChannel,
            session: u64,
        ) -> Result<Bound, String> {
            for nth in 0..ASKS_AFTER_EXIT {
                if nth > 0 {
                    std::thread::sleep(ASK_AFTER_EXIT_EVERY);
                }
                if *lock(&self.shared.stage) == Stage::Gone {
                    return Err(String::new());
                }
                match ch.query(session) {
                    Ok(Query::Bound(b)) => return Ok(b),
                    Ok(Query::Unknown) => return Err(NOT_TAKEN.into()),
                    Err(_) => {}
                }
            }
            Err(STOPPED_FIRST.into())
        }

        fn transfer(&self) -> Option<Outcome> {
            let local = |why: String| Some(Outcome::Local { why });
            let mut ch = match self.connector.connect() {
                Ok(ch) => ch,
                Err(e) => {
                    *lock(&self.shared.stage) = Stage::Done;
                    return local(e.text().to_owned());
                }
            };
            let offered = self.offer(ch.as_mut());
            // The last moment to stop: under the lock a cancel and a
            // closing window are either seen here or come too late.
            let committed = offered.and_then(|o| {
                let mut stage = lock(&self.shared.stage);
                if *stage == Stage::Before {
                    *stage = Stage::Committed;
                    Ok(o)
                } else {
                    Err(HandoverError::Failed(STOPPED.into()))
                }
            });
            let (name, ids) = match committed {
                Ok(o) => o,
                Err(e) => {
                    // The daemon lets go first, then the panes read again.
                    ch.abandon(e.text());
                    drop(ch);
                    self.resume_all();
                    *lock(&self.shared.stage) = Stage::Done;
                    return local(e.text().to_owned());
                }
            };
            let bound = match ch.end() {
                Ok(b) => Ok(b),
                Err(HandoverError::Channel(_)) => {
                    let _ = self.tx.send(Event::Unknown);
                    self.waker.wake();
                    self.ask(ch.as_mut(), ids.session)
                }
                Err(e) => Err(e.text().to_owned()),
            };
            self.settle(name, &ids, bound)
        }
    }

    fn run(job: &Job) {
        if let Some(outcome) = job.transfer() {
            let _ = job.tx.send(Event::Done(outcome));
            job.waker.wake();
        }
    }

    fn blank_facts(profile: Option<String>, program: &str, integrated: bool) -> PaneFacts {
        PaneFacts {
            pane: wire::PaneId(0),
            instance: wire::Instance(1),
            profile,
            program: program.to_owned(),
            integrated,
            exited: None,
            command_since_ms: None,
            program_running: None,
            monitor_activity: false,
            monitor_silence_s: 0,
        }
    }

    impl TerminalWindow {
        /// Uses `connector` for this window's hand-over instead of the
        /// process's ([`crate::instance::set_handover_connector`]).
        pub fn set_handover_connector(&mut self, connector: Option<Arc<dyn HandoverConnector>>) {
            self.handover = connector;
        }

        /// A hand-over is under way or its outcome is not known yet.
        #[must_use]
        pub fn handover_active(&self) -> bool {
            self.promote.is_some()
        }

        /// The transfer runs or its outcome is unknown: the layout must
        /// not change.
        pub(in crate::window) fn handover_busy(&self) -> bool {
            self.promote
                .as_ref()
                .is_some_and(|p| !matches!(p.phase, Phase::Binding { .. }))
        }

        /// Whether a way to the session daemon is installed.
        pub(in crate::window) fn handover_possible(&self) -> bool {
            self.handover.is_some() || crate::instance::handover_connector().is_some()
        }

        /// Whether a hand-over could start now: a plain window with a way
        /// to the daemon, no hand-over under way, and in every pane a
        /// local program.
        pub(in crate::window) fn handover_ready(&self) -> bool {
            self.session.is_none()
                && self.promote.is_none()
                && self.handover_possible()
                && self.model.layout().pane_ids().iter().all(|id| {
                    self.panes.get(id).is_some_and(|st| {
                        st.pane
                            .handover_handle()
                            .is_ok_and(|h| h.movable() || h.exit().is_some())
                    })
                })
        }

        /// The transfer runs: its outcome is on the way.
        pub(in crate::window) fn handover_transfers(&self) -> bool {
            self.promote
                .as_ref()
                .is_some_and(|p| matches!(p.phase, Phase::Transfer))
        }

        /// A hand-over is under way in any phase.
        pub(in crate::window) fn handover_holds(&self) -> bool {
            self.promote.is_some()
        }

        /// A request to close the window while the transfer runs: nothing
        /// is started and nothing is stopped; the window closes when the
        /// session is made, and stays when it is not. `false` when no
        /// transfer runs (also when its outcome is unknown: that window
        /// closes the usual way, see
        /// [`handover_before_close`](Self::handover_before_close)).
        pub(in crate::window) fn handover_then_close(&mut self, host: &mut dyn Host) -> bool {
            let Some(p) = self.promote.as_mut() else {
                return false;
            };
            if !matches!(p.phase, Phase::Transfer) {
                return false;
            }
            // One pane or tab is on its way: the window closes the usual
            // way (asking first) once that is settled.
            if matches!(p.then, Then::Part(_)) {
                p.reclose = true;
                return true;
            }
            // A transfer that was told to stop ends with the window as
            // it was: its banner stays.
            let stopping = *lock(&p.shared.stage) == Stage::Cancelled;
            if p.then != Then::Close && !stopping {
                p.then = Then::Close;
                self.banner = Some(Banner {
                    text: DETACHING.into(),
                    until: None,
                });
                host.request_redraw();
            }
            true
        }

        /// The window is about to end its panes: a transfer not yet final
        /// is stopped; one whose outcome is unknown releases the panes
        /// instead, so nothing here signals them.
        pub(in crate::window) fn handover_before_close(&mut self) {
            self.promote = None;
        }

        /// `session_detach` and `session_promote` in a plain window: starts
        /// the hand-over, or stops the one that runs.
        pub(in crate::window) fn handover_start(
            &mut self,
            host: &mut dyn Host,
            then: Then,
        ) -> Result<(), ActionError> {
            self.handover_start_named(host, then, None)
        }

        /// [`handover_start`](Self::handover_start) under `name` (a valid
        /// session name) instead of the window's own; the window takes the
        /// session's name once the daemon runs it.
        pub(in crate::window) fn handover_start_named(
            &mut self,
            host: &mut dyn Host,
            then: Then,
            name: Option<String>,
        ) -> Result<(), ActionError> {
            if self.session.is_some() {
                return Err(ActionError::Unavailable(
                    "this window already shows a session",
                ));
            }
            if let Some(p) = self.promote.as_ref() {
                let mut stage = lock(&p.shared.stage);
                if *stage != Stage::Before {
                    return Err(ActionError::Unavailable(
                        "the session is being made and can no longer be stopped",
                    ));
                }
                *stage = Stage::Cancelled;
                drop(stage);
                self.banner = Some(Banner {
                    text: STOPPING.into(),
                    until: None,
                });
                host.request_redraw();
                return Ok(());
            }
            let connector = self
                .handover
                .clone()
                .or_else(crate::instance::handover_connector)
                .ok_or(ActionError::Unavailable(
                    "sessions are not set up in this program",
                ))?;
            // Each pane's terminal gets its final size before its state is
            // taken; from here until the outcome is known nothing here
            // resizes a pane (`sync_grid`).
            self.handover_sizes();
            let layout = self.model.layout().clone();
            let mut panes = Vec::new();
            for id in layout.pane_ids() {
                let unsupported = ActionError::Unavailable(
                    "a pane of this window does not run a local program and cannot move to a session",
                );
                let Some(st) = self.panes.get(&id) else {
                    return Err(unsupported);
                };
                let Ok(handle) = st.pane.handover_handle() else {
                    return Err(unsupported);
                };
                if !handle.movable() && handle.exit().is_none() {
                    return Err(ActionError::Unavailable(NO_HOST));
                }
                let cwd = st
                    .pane
                    .process_cwd()
                    .and_then(|p| p.to_str().map(str::to_owned))
                    .filter(|p| p.len() <= 4096 && !p.chars().any(char::is_control));
                let title: String = st.title.chars().take(256).collect();
                panes.push(JobPane {
                    id,
                    handle,
                    facts: blank_facts(st.profile.clone(), &st.program, st.integrated),
                    marked: st.ssh.as_ref().is_some_and(|v| v.mark_seen),
                    start: PaneStart {
                        pane: 0,
                        profile: st.profile.clone(),
                        // The window does not keep a pane's argument list:
                        // empty stands for the profile's own program.
                        argv: Vec::new(),
                        cwd,
                        title,
                    },
                });
            }
            let tabs: Vec<TabId> = self.model.tabs().iter().map(|t| t.id()).collect();
            let in_tabs: usize = self
                .model
                .tabs()
                .iter()
                .map(|t| t.tree().panes().len())
                .sum();
            let parked = self.model.tray().len();
            let (cols, rows) = self.handover_cells();
            let shared = Arc::new(Shared {
                stage: Mutex::new(Stage::Before),
                handles: panes.iter().map(|p| p.handle.clone()).collect(),
            });
            let (tx, rx) = mpsc::channel();
            let job = Job {
                connector: connector.clone(),
                shared: shared.clone(),
                name: name
                    .filter(|n| super::valid_name(n))
                    .unwrap_or_else(|| self.name.0.clone()),
                cols,
                rows,
                layout,
                tabs,
                in_tabs: u32::try_from(in_tabs).unwrap_or(u32::MAX),
                parked: u32::try_from(parked).unwrap_or(u32::MAX),
                panes,
                tx,
                waker: self.pane().waker().clone(),
            };
            // Typed keys wait from here on.
            for st in self.panes.values() {
                st.hold_input();
            }
            let spawned = std::thread::Builder::new()
                .name("window-handover".into())
                .spawn(move || run(&job));
            if spawned.is_err() {
                for st in self.panes.values() {
                    st.release_input();
                }
                return Err(ActionError::Unavailable("the system refused a new thread"));
            }
            self.promote = Some(Box::new(Promote {
                then,
                shared,
                rx,
                connector,
                phase: Phase::Transfer,
                report: None,
                reclose: false,
            }));
            self.banner = Some(Banner {
                text: match then {
                    Then::Close => DETACHING,
                    Then::Keep => PROMOTING,
                    Then::Part(_) => super::PART_DETACHING,
                }
                .into(),
                until: None,
            });
            host.request_redraw();
            Ok(())
        }

        /// Why the pane or tab `part` cannot be handed over now; `None`
        /// when it can: a plain window with a way to the daemon, no
        /// hand-over under way, and in each of its panes a local program.
        pub(in crate::window) fn handover_part_refusal(
            &self,
            part: super::Part,
        ) -> Option<&'static str> {
            if self.session.is_some() {
                return Some("this window already shows a session");
            }
            if self.promote.is_some() {
                return Some("a part of this window is being moved to a session");
            }
            if !self.handover_possible() {
                return Some("sessions are not set up in this program");
            }
            let panes = match part {
                super::Part::Pane(p) => vec![p],
                super::Part::Tab(t) => self.tab_panes(t),
            };
            if panes.is_empty() {
                return Some("it is not in this window");
            }
            for id in panes {
                let Some(handle) = self
                    .panes
                    .get(&id)
                    .and_then(|st| st.pane.handover_handle().ok())
                else {
                    return Some(
                        "a pane of it does not run a local program and cannot move to a session",
                    );
                };
                if !handle.movable() && handle.exit().is_none() {
                    return Some(NO_HOST);
                }
            }
            None
        }

        /// Hands one pane or one tab of this plain window to the session
        /// daemon as a session of its own, named `name` (a valid name; the
        /// next free one when it is taken; `None`: the window's own name
        /// with a number). The rest of the window stays as it is; the part
        /// leaves the window once the daemon runs it
        /// ([`part_done`](Self::part_done)). The part must not be the
        /// window's last: that is the whole window's hand-over.
        pub(in crate::window) fn handover_start_part(
            &mut self,
            host: &mut dyn Host,
            part: super::Part,
            name: Option<String>,
        ) -> Result<(), ActionError> {
            if let Some(why) = self.handover_part_refusal(part) {
                return Err(ActionError::Unavailable(why));
            }
            let connector = self
                .handover
                .clone()
                .or_else(crate::instance::handover_connector)
                .ok_or(ActionError::Unavailable(
                    "sessions are not set up in this program",
                ))?;
            self.handover_sizes();
            let (cols, rows) = self.handover_cells();
            let cx = crate::session_layout::MoveCtx {
                cols,
                rows,
                now_ms: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
            };
            // The part on its own, taken from a copy: the window's own
            // layout changes only once the daemon runs the part.
            let mut copy = self.model.layout().clone();
            let layout = match part {
                super::Part::Tab(t) => copy
                    .take_tab(t, cx)
                    .map(|(moved, _)| SessionLayout::from_moved_tab(moved)),
                super::Part::Pane(p) => copy
                    .take_pane(p, cx)
                    .map(|(moved, _)| SessionLayout::from_moved_pane(moved, TabId::next())),
            }
            .map_err(|_| ActionError::Unavailable("it cannot be moved to a session"))?;
            let mut panes = Vec::new();
            for id in layout.pane_ids() {
                let unsupported = ActionError::Unavailable(
                    "a pane of it does not run a local program and cannot move to a session",
                );
                let Some(st) = self.panes.get(&id) else {
                    return Err(unsupported);
                };
                let Ok(handle) = st.pane.handover_handle() else {
                    return Err(unsupported);
                };
                let cwd = st
                    .pane
                    .process_cwd()
                    .and_then(|p| p.to_str().map(str::to_owned))
                    .filter(|p| p.len() <= 4096 && !p.chars().any(char::is_control));
                let title: String = st.title.chars().take(256).collect();
                panes.push(JobPane {
                    id,
                    handle,
                    facts: blank_facts(st.profile.clone(), &st.program, st.integrated),
                    marked: st.ssh.as_ref().is_some_and(|v| v.mark_seen),
                    start: PaneStart {
                        pane: 0,
                        profile: st.profile.clone(),
                        argv: Vec::new(),
                        cwd,
                        title,
                    },
                });
            }
            let tabs: Vec<TabId> = layout.tabs().iter().map(|t| t.id()).collect();
            let in_tabs: usize = layout.tabs().iter().map(|t| t.tree().panes().len()).sum();
            let shared = Arc::new(Shared {
                stage: Mutex::new(Stage::Before),
                handles: panes.iter().map(|p| p.handle.clone()).collect(),
            });
            let held: Vec<PaneId> = panes.iter().map(|p| p.id).collect();
            let (tx, rx) = mpsc::channel();
            let job = Job {
                connector: connector.clone(),
                shared: shared.clone(),
                name: name
                    .filter(|n| super::valid_name(n))
                    .unwrap_or_else(|| self.name.0.clone()),
                cols,
                rows,
                layout,
                tabs,
                in_tabs: u32::try_from(in_tabs).unwrap_or(u32::MAX),
                parked: 0,
                panes,
                tx,
                waker: self.pane().waker().clone(),
            };
            // Typed keys for the part wait from here on; the rest of the
            // window types as before.
            for id in &held {
                if let Some(st) = self.panes.get(id) {
                    st.hold_input();
                }
            }
            let spawned = std::thread::Builder::new()
                .name("part-handover".into())
                .spawn(move || run(&job));
            if spawned.is_err() {
                for id in &held {
                    if let Some(st) = self.panes.get(id) {
                        st.release_input();
                    }
                }
                return Err(ActionError::Unavailable("the system refused a new thread"));
            }
            self.promote = Some(Box::new(Promote {
                then: Then::Part(part),
                shared,
                rx,
                connector,
                phase: Phase::Transfer,
                report: None,
                reclose: false,
            }));
            self.banner = Some(Banner {
                text: super::PART_DETACHING.into(),
                until: None,
            });
            host.request_redraw();
            Ok(())
        }

        /// The daemon answered for one pane or tab: it leaves the window
        /// (its programs run on in the new session, never signalled from
        /// here), and a toast says where it went; or the window is as it
        /// was and a banner says why.
        fn part_done(
            &mut self,
            host: &mut dyn Host,
            part: super::Part,
            outcome: Outcome,
            now: Instant,
        ) {
            let panes = match part {
                super::Part::Pane(p) => vec![p],
                super::Part::Tab(t) => self.tab_panes(t),
            };
            match outcome {
                Outcome::Local { why } => {
                    for id in &panes {
                        if let Some(st) = self.panes.get(id) {
                            st.release_input();
                        }
                    }
                    self.show_banner(why, BannerKind::Warning);
                    self.record_stayed();
                    host.request_redraw();
                }
                Outcome::Bound {
                    name, not_started, ..
                } => {
                    if !not_started.is_empty() {
                        // What the daemon could not start stays here; the
                        // rest says where it went, as an ended pane does.
                        for id in &panes {
                            let Some(st) = self.panes.get_mut(id) else {
                                continue;
                            };
                            if not_started.contains(id) {
                                st.release_input();
                            } else {
                                st.drop_input();
                                st.exited.get_or_insert(None);
                                st.exit_banner =
                                    Some(format!("This pane now runs in the session {name}."));
                            }
                        }
                        self.show_banner(
                            format!(
                                "A pane could not move and stays in this window. The others now run in the session {name}."
                            ),
                            BannerKind::Warning,
                        );
                        host.request_redraw();
                        return;
                    }
                    // Keys typed while it moved have nowhere to go: the
                    // window does not show the new session.
                    for id in &panes {
                        if let Some(st) = self.panes.get(id) {
                            st.drop_input();
                        }
                    }
                    // The panes were handed over: closing them here ends
                    // nothing.
                    match part {
                        super::Part::Pane(p) => self.remove_pane(host, p, None),
                        super::Part::Tab(t) => self.remove_tab(host, t, None),
                    }
                    self.record_window();
                    self.part_detached(host, &name, now);
                }
            }
        }

        /// The hand-over that has just started reports its outcome once:
        /// the session's name, or why the window is as it was. Nothing is
        /// sent while the outcome is unknown; a window that goes away
        /// first drops the sender. `name_before` is the name the window
        /// takes back if the hand-over fails.
        pub(in crate::window) fn handover_report(
            &mut self,
            name_before: Option<super::KeptName>,
        ) -> Receiver<HandoverReport> {
            let (tx, rx) = mpsc::channel();
            if let Some(p) = self.promote.as_mut() {
                p.report = Some(Report { tx, name_before });
            }
            rx
        }

        /// Brings every shown pane to its place's size and applies the
        /// terminal sizes that were still held back, so that what the
        /// daemon gets (the saved state and the terminal itself) agree.
        fn handover_sizes(&mut self) {
            self.sync_grid();
            for st in self.panes.values_mut() {
                if let Some((ws, _)) = st.pty_pending.take()
                    && st.pty_sent != Some(ws)
                {
                    st.pane.resize(ws);
                    st.pty_sent = Some(ws);
                }
            }
        }

        /// The session's size: the window's area in cells.
        fn handover_cells(&self) -> (u16, u16) {
            let (cols, rows) = self.available_cells();
            (cols.clamp(1, 4096), rows.clamp(1, 4096))
        }

        /// Takes the worker's news. Returns whether to redraw.
        pub(in crate::window) fn handover_wake(
            &mut self,
            host: &mut dyn Host,
            now: Instant,
        ) -> bool {
            let Some(p) = self.promote.as_mut() else {
                return false;
            };
            let mut redraw = false;
            let mut done = None;
            loop {
                match p.rx.try_recv() {
                    Ok(Event::Unknown) => {
                        p.phase = Phase::Unknown;
                        self.banner = Some(Banner {
                            text: UNKNOWN.into(),
                            until: None,
                        });
                        redraw = true;
                    }
                    Ok(Event::Done(o)) => {
                        done = Some(o);
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        // The worker ended without an outcome. Before the
                        // end was sent the daemon holds nothing; after it
                        // the panes stay paused: nothing here may read.
                        let mut stage = lock(&p.shared.stage);
                        if matches!(p.phase, Phase::Transfer | Phase::Unknown)
                            && matches!(*stage, Stage::Before | Stage::Cancelled)
                        {
                            *stage = Stage::Done;
                            for h in &p.shared.handles {
                                h.resume();
                            }
                            done = Some(Outcome::Local {
                                why: "Making the window a session stopped unexpectedly. The window is as it was."
                                    .into(),
                            });
                        }
                        break;
                    }
                }
            }
            if let Some(o) = done {
                self.handover_done(host, o, now);
                redraw = true;
            }
            redraw | self.handover_binding(host, now)
        }

        fn handover_done(&mut self, host: &mut dyn Host, outcome: Outcome, now: Instant) {
            let Some(p) = self.promote.as_mut() else {
                return;
            };
            let then = p.then;
            let connector = p.connector.clone();
            let report = p.report.take();
            self.banner = None;
            if let Then::Part(part) = then {
                let reclose = p.reclose;
                self.promote = None;
                self.part_done(host, part, outcome, now);
                if reclose {
                    self.close_window_action(host);
                }
                return;
            }
            match outcome {
                Outcome::Local { why } => {
                    self.promote = None;
                    for st in self.panes.values() {
                        st.release_input();
                    }
                    if let Some(r) = report {
                        if let Some(before) = r.name_before {
                            self.name.take_back(before);
                        }
                        let _ = r.tx.send(HandoverReport::Failed(why.clone()));
                    }
                    self.show_banner(why, BannerKind::Warning);
                    self.record_stayed();
                }
                Outcome::Bound {
                    name,
                    ids,
                    not_started,
                } => {
                    // The name it had before the request is free again.
                    let report = report.map(|r| r.tx);
                    let _ = self.name.set(&name);
                    if let Some(tx) = report {
                        let _ = tx.send(HandoverReport::Session(name.clone()));
                    }
                    if !not_started.is_empty() {
                        // The window stays plain with what the daemon
                        // could not take.
                        self.promote = None;
                        self.handover_moved(&name, &not_started);
                        let n = not_started.len();
                        self.show_banner(
                            format!(
                                "{n} {} could not move and {} in this window. The others now run in the session {name}.",
                                if n == 1 { "pane" } else { "panes" },
                                if n == 1 { "stays" } else { "stay" },
                            ),
                            BannerKind::Warning,
                        );
                        self.record_stayed();
                        return;
                    }
                    self.record_handed_over(&name);
                    let held = self.panes.values().any(super::PaneState::holds_input);
                    if then == Then::Close && !held {
                        self.promote = None;
                        host.close(None);
                        return;
                    }
                    let waker = self.pane().waker().clone();
                    match connector.attach(&name, waker) {
                        Ok(link) => {
                            let deadline = (then == Then::Close).then(|| now + CLOSE_WAIT);
                            if let Some(p) = self.promote.as_mut() {
                                p.phase = Phase::Binding {
                                    wire: ids.iter().map(|(p, w)| (*w, *p)).collect(),
                                    laid_out: false,
                                    waiting: ids.iter().map(|(p, _)| *p).collect(),
                                    deadline,
                                };
                            }
                            if let Some(at) = deadline {
                                host.schedule_wake(at);
                            }
                            self.attach_session(host, link);
                        }
                        Err(e) if then == Then::Close => {
                            let _ = e;
                            self.promote = None;
                            host.close(None);
                        }
                        Err(e) => {
                            self.promote = None;
                            self.handover_moved(&name, &[]);
                            self.show_banner(
                                format!(
                                    "The session {name} runs in the background, but this window could not show it: {e}"
                                ),
                                BannerKind::Warning,
                            );
                        }
                    }
                }
            }
        }

        /// The window stays plain after the daemon took its panes (all
        /// but `kept`): each pane that moved says where it went, as an
        /// ended pane does.
        fn handover_moved(&mut self, name: &str, kept: &[PaneId]) {
            for (id, st) in &mut self.panes {
                if kept.contains(id) {
                    st.release_input();
                } else {
                    st.drop_input();
                    st.exited.get_or_insert(None);
                    st.exit_banner = Some(format!("This pane now runs in the session {name}."));
                }
            }
        }

        /// The session's first layout arrived in a window that has just
        /// become that session: each pane's state moves to the session's
        /// id for it, so the pane keeps showing its last frame until its
        /// mirror arrives. Call before placeholders are made. Returns
        /// whether it did that.
        pub(in crate::window) fn handover_layout(&mut self, facts: &[(PaneId, PaneFacts)]) -> bool {
            let Some(Phase::Binding {
                wire,
                laid_out,
                waiting,
                ..
            }) = self.promote.as_mut().map(|p| &mut p.phase)
            else {
                return false;
            };
            if *laid_out {
                return false;
            }
            *laid_out = true;
            waiting.clear();
            let mut old: HashMap<u64, super::PaneState> = wire
                .drain()
                .filter_map(|(w, id)| self.panes.remove(&id).map(|st| (w, st)))
                .collect();
            for (new, f) in facts {
                if let Some(st) = old.remove(&f.pane.0) {
                    self.panes.insert(*new, st);
                    waiting.insert(*new);
                }
            }
            // What is left in `old` is not in the session: dropped. The
            // panes were released, so that signals nothing.
            true
        }

        /// A session pane's mirror replaced the pane's last local frame:
        /// the keys kept for it go to the session.
        pub(in crate::window) fn handover_mirror(&mut self, pane: PaneId) {
            let Some(Phase::Binding { waiting, .. }) = self.promote.as_mut().map(|p| &mut p.phase)
            else {
                return;
            };
            if waiting.remove(&pane)
                && let Some(st) = self.panes.get(&pane)
            {
                st.release_input();
            }
        }

        /// Ends the binding once every pane shows its mirror (or the
        /// session ended, or a closing window waited long enough).
        fn handover_binding(&mut self, host: &mut dyn Host, now: Instant) -> bool {
            let Some(p) = self.promote.as_ref() else {
                return false;
            };
            let Phase::Binding {
                laid_out,
                waiting,
                deadline,
                ..
            } = &p.phase
            else {
                return false;
            };
            let ended = self.session.as_ref().is_none_or(|s| s.end.is_some());
            let late = deadline.is_some_and(|d| now >= d);
            if !(ended || late || (*laid_out && waiting.is_empty())) {
                return false;
            }
            let then = p.then;
            self.promote = None;
            for st in self.panes.values() {
                if st.holding() {
                    // No mirror came for it: nothing can take the keys.
                    st.drop_input();
                }
            }
            if then == Then::Close {
                self.detach_session();
                host.close(None);
            }
            true
        }
    }
}
