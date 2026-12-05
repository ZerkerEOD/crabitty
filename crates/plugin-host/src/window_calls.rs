//! The host side of the interfaces `windows` and `sessions2` of plugin API
//! 1.2, and the window events of `windows-guest`.
//!
//! A plugin is not trusted. Every call here checks its capability first,
//! then the shape of each argument, then its own rate limit (counted per
//! plugin; over it the call answers `limited` and changes nothing), and
//! only then does any work. What needs the UI thread is filed as a
//! [`WindowCall`] and answered through [`deliver_answer`].
//!
//! A layout is named, never given as a path or as text: the name passes
//! [`name_ok`] before it is joined to the user's layouts folder. The file
//! is read once on the plugin's worker; the same bytes are counted, shown
//! to the user in the question and hashed, and the shell admits the file
//! as it admits one from the command line, which refuses other bytes.

use std::collections::{BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crabitty_config::layout as lay;
use crabitty_core::ConfirmRequest;
use crabitty_core::layout::WindowId;
use crabitty_core::plugins::windows::{
    Parts, WindowAnswer, WindowCall, WindowError, WindowEvent, WindowShown, WindowSnapshot,
    WindowWant,
};
use crabitty_core::plugins::{PaneOpenError, PluginRequest};
use crabitty_plugin_api::{Capability, TrustLevel};

use crate::bindings::plugin::crabitty::plugin::{sessions2, types, windows};
use crate::bindings::plugin::exports::crabitty::plugin::windows_guest;
use crate::caps::Check;
use crate::ctx::{OPEN_WAIT, PluginCtx, UI_WAIT};
use crate::env::{HostEnv, OpenReply, lock};
use crate::sanitize;

type Error = types::Error;
type R<T> = Result<T, Error>;

/// Most windows a plugin opened that may be open at the same time.
pub const MAX_OPEN_WINDOWS: usize = 16;
/// Windows a plugin may open at once before it has to wait.
pub const OPEN_BURST: u32 = 8;
/// How long until a plugin may open one more window.
pub const OPEN_EVERY: Duration = Duration::from_secs(5);
/// Most window events delivered to a plugin in a second.
pub const EVENTS_PER_SECOND: usize = 20;
/// Most window events waiting for one plugin; beyond, new ones are
/// dropped.
pub const MAX_QUEUED_EVENTS: usize = 256;
/// Longest wait for the shell to open the windows of a layout.
pub const LAYOUT_WAIT: Duration = Duration::from_secs(30);
/// Most columns and rows a plugin may ask for.
pub const MAX_COLUMNS: u32 = 1000;
/// Most rows a plugin may ask for.
pub const MAX_ROWS: u32 = 500;
/// The farthest position a plugin may ask for, in each direction.
pub const MAX_POSITION: i32 = 100_000;

const NAME_RULE: &str = "a name has 1 to 64 letters, digits, dots, underscores and dashes, and \
                         does not start with a dot or a dash";
const PLACE_RULE: &str =
    "a workspace or monitor name has 1 to 128 letters, digits and the signs _ . : + -";

/// Whether `name` may name a layout or a session in a plugin's call: the
/// layout name rule, and not starting with a dot or a dash (so `..` is no
/// name, and no name looks like an option).
#[must_use]
pub fn name_ok(name: &str) -> bool {
    lay::valid_layout_name(name) && !name.starts_with(['.', '-'])
}

/// At most `max` calls in any span of `span`.
#[derive(Debug)]
struct Rate {
    max: usize,
    span: Duration,
    times: VecDeque<Instant>,
}

impl Rate {
    const fn new(max: usize, span: Duration) -> Self {
        Self {
            max,
            span,
            times: VecDeque::new(),
        }
    }

    fn allow_at(&mut self, now: Instant) -> bool {
        while let Some(&t) = self.times.front() {
            if now.saturating_duration_since(t) >= self.span {
                self.times.pop_front();
            } else {
                break;
            }
        }
        if self.times.len() < self.max {
            self.times.push_back(now);
            true
        } else {
            false
        }
    }
}

/// A bucket of `size` that gets one back every `every`.
#[derive(Debug)]
struct Bucket {
    size: u32,
    every: Duration,
    have: u32,
    since: Option<Instant>,
}

impl Bucket {
    const fn new(size: u32, every: Duration) -> Self {
        Self {
            size,
            every,
            have: size,
            since: None,
        }
    }

    fn allow_at(&mut self, now: Instant) -> bool {
        if let Some(since) = self.since {
            let back =
                now.saturating_duration_since(since).as_millis() / self.every.as_millis().max(1);
            let back = u32::try_from(back).unwrap_or(u32::MAX);
            if back > 0 {
                self.have = self.have.saturating_add(back).min(self.size);
                // Not full: fewer than `size` came back, so the product
                // below is small.
                self.since = (self.have < self.size).then(|| since + self.every * back);
            }
        }
        if self.have == 0 {
            return false;
        }
        self.have -= 1;
        if self.since.is_none() {
            self.since = Some(now);
        }
        true
    }
}

/// The calls that have a rate limit of their own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Limit {
    /// `list-windows`: 10 a second.
    List,
    /// `can-place`: 10 a second.
    Support,
    /// `list-layouts`: 10 a second.
    Layouts,
    /// `restore-pending`: 10 a second.
    Pending,
    /// `place`: 32 in 10 seconds.
    Place,
    /// `restore`: one in 10 seconds.
    Restore,
    /// `apply-layout`: one in 10 seconds.
    Apply,
    /// `save-layout`: one in 10 seconds.
    Save,
    /// `create-session`: 8 a minute.
    Create,
}

#[derive(Debug)]
struct Inner {
    list: Rate,
    support: Rate,
    layouts: Rate,
    pending: Rate,
    place: Rate,
    restore: Rate,
    apply: Rate,
    save: Rate,
    create: Rate,
    open: Bucket,
    events: Rate,
    /// Windows this plugin opened that are open.
    opened: BTreeSet<u64>,
    /// `open-window` calls the shell has not answered yet.
    opening: usize,
    /// Tokens of `open-window` calls that gave up waiting; each still
    /// counts as a window until the shell answers.
    late: BTreeSet<u64>,
    queue: VecDeque<WindowEvent>,
}

/// What the host keeps about windows for one plugin instance: its rate
/// limits, the windows it opened, and its window events.
#[derive(Debug)]
pub struct PluginWindows {
    inner: Mutex<Inner>,
    /// The plugin has no `windows-guest` export (stop queueing).
    no_export: AtomicBool,
}

impl Default for PluginWindows {
    fn default() -> Self {
        let second = Duration::from_secs(1);
        let ten = Duration::from_secs(10);
        Self {
            inner: Mutex::new(Inner {
                list: Rate::new(10, second),
                support: Rate::new(10, second),
                layouts: Rate::new(10, second),
                pending: Rate::new(10, second),
                place: Rate::new(32, ten),
                restore: Rate::new(1, ten),
                apply: Rate::new(1, ten),
                save: Rate::new(1, ten),
                create: Rate::new(8, Duration::from_secs(60)),
                open: Bucket::new(OPEN_BURST, OPEN_EVERY),
                events: Rate::new(EVENTS_PER_SECOND, second),
                opened: BTreeSet::new(),
                opening: 0,
                late: BTreeSet::new(),
                queue: VecDeque::new(),
            }),
            no_export: AtomicBool::new(false),
        }
    }
}

impl PluginWindows {
    /// Counts one call against `limit`. `false`: over the limit.
    pub(crate) fn allow(&self, limit: Limit, now: Instant) -> bool {
        let mut i = lock(&self.inner);
        let rate = match limit {
            Limit::List => &mut i.list,
            Limit::Support => &mut i.support,
            Limit::Layouts => &mut i.layouts,
            Limit::Pending => &mut i.pending,
            Limit::Place => &mut i.place,
            Limit::Restore => &mut i.restore,
            Limit::Apply => &mut i.apply,
            Limit::Save => &mut i.save,
            Limit::Create => &mut i.create,
        };
        rate.allow_at(now)
    }

    /// Counts one `open-window`: refused when the plugin has
    /// [`MAX_OPEN_WINDOWS`] windows open or on their way, or opened
    /// [`OPEN_BURST`] and has not waited. `true` reserves a window until
    /// [`end_open`](Self::end_open) or [`late_reply`](Self::late_reply).
    pub(crate) fn begin_open(&self, now: Instant) -> bool {
        let mut i = lock(&self.inner);
        if i.opened.len() + i.opening >= MAX_OPEN_WINDOWS {
            return false;
        }
        if !i.open.allow_at(now) {
            return false;
        }
        i.opening += 1;
        true
    }

    /// The shell answered an `open-window`: the window it opened, or none.
    pub(crate) fn end_open(&self, window: Option<u64>) {
        let mut i = lock(&self.inner);
        i.opening = i.opening.saturating_sub(1);
        if let Some(w) = window {
            i.opened.insert(w);
        }
    }

    /// An `open-window` gave up waiting for the shell. Its window stays
    /// counted until the shell answers.
    pub(crate) fn open_late(&self, token: u64) {
        lock(&self.inner).late.insert(token);
    }

    /// The shell answered a call nobody waits for any more. `true`: it was
    /// an `open-window` of this plugin.
    pub(crate) fn late_reply(&self, token: u64, window: Option<u64>) -> bool {
        let mut i = lock(&self.inner);
        if !i.late.remove(&token) {
            return false;
        }
        i.opening = i.opening.saturating_sub(1);
        if let Some(w) = window {
            i.opened.insert(w);
        }
        true
    }

    /// A window closed.
    pub(crate) fn closed(&self, window: u64) {
        lock(&self.inner).opened.remove(&window);
    }

    /// How many windows the plugin opened are open or on their way.
    #[cfg(test)]
    pub(crate) fn open_count(&self) -> usize {
        let i = lock(&self.inner);
        i.opened.len() + i.opening
    }

    /// Queues a window event. Several changes of one window that wait
    /// become one; what waits about a window that closes is dropped but
    /// that it opened. `false`: not queued.
    pub(crate) fn push(&self, event: WindowEvent) -> bool {
        if self.no_export.load(Ordering::Acquire) {
            return false;
        }
        let mut i = lock(&self.inner);
        match event {
            WindowEvent::Changed(_) if i.queue.contains(&event) => return false,
            WindowEvent::Closed(id) => i.queue.retain(
                |e| !matches!(e, WindowEvent::Changed(w) | WindowEvent::Focused(w) if *w == id),
            ),
            _ => {}
        }
        if i.queue.len() >= MAX_QUEUED_EVENTS {
            return false;
        }
        i.queue.push_back(event);
        true
    }

    /// The next event to deliver, when the rate allows one now.
    pub(crate) fn next_event(&self, now: Instant) -> Option<WindowEvent> {
        let mut i = lock(&self.inner);
        if i.queue.is_empty() || !i.events.allow_at(now) {
            return None;
        }
        i.queue.pop_front()
    }

    /// Whether events wait.
    pub(crate) fn waiting(&self) -> bool {
        !lock(&self.inner).queue.is_empty()
    }

    /// The plugin has no handler for window events: drop what waits and
    /// queue nothing more.
    pub(crate) fn no_export(&self) {
        self.no_export.store(true, Ordering::Release);
        lock(&self.inner).queue.clear();
    }
}

/// Who an answer from the shell was for.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Delivered {
    /// A call that waited for it.
    Waiter,
    /// Nobody waits any more (the call gave up): what the shell did.
    Nobody(Result<WindowAnswer, WindowError>),
}

/// Hands the shell's answer for `token` to the call that waits for it: a
/// call of `windows`, or a `terminal.open` with `new-window`, which gets
/// the pane of the window that opened.
pub(crate) fn deliver_answer(
    env: &HostEnv,
    token: u64,
    result: Result<WindowAnswer, WindowError>,
) -> Delivered {
    if let Some(tx) = lock(&env.window_replies).remove(&token) {
        let _ = tx.send(result);
        return Delivered::Waiter;
    }
    if let Some(tx) = lock(&env.open_replies).remove(&token) {
        let _ = tx.send(open_reply_of(result));
        return Delivered::Waiter;
    }
    Delivered::Nobody(result)
}

/// A shell's answer to a `terminal.open` with `new-window`, as the call
/// that waits for it takes it: the pane of the new window, or why none
/// opened (a shell without a reason: the sentence the call always gave).
fn open_reply_of(result: Result<WindowAnswer, WindowError>) -> OpenReply {
    match result {
        Ok(WindowAnswer::Opened { pane, .. }) => Ok(pane.0),
        Err(WindowError::Invalid(m)) => Err(PaneOpenError::Invalid(m)),
        Err(WindowError::Other(m) | WindowError::Unsupported(m)) if !m.trim().is_empty() => {
            Err(PaneOpenError::Other(m))
        }
        _ => Err(PaneOpenError::Other(crate::ctx::OPEN_FAILED.into())),
    }
}

fn error_of(e: WindowError) -> Error {
    match e {
        WindowError::Invalid(m) => Error::Invalid(sanitize::line(&m, 256)),
        WindowError::Gone => Error::Gone,
        WindowError::Cancelled => Error::Cancelled,
        WindowError::Unsupported(m) => Error::Unsupported(sanitize::line(&m, 256)),
        WindowError::Other(m) => Error::Other(sanitize::line(&m, 256)),
    }
}

fn unexpected() -> Error {
    Error::Other("the window gave an answer that does not fit the call".into())
}

fn state_of(s: WindowShown) -> windows::WindowState {
    match s {
        WindowShown::Normal => windows::WindowState::Normal,
        WindowShown::Maximized => windows::WindowState::Maximized,
        WindowShown::Fullscreen => windows::WindowState::Fullscreen,
    }
}

fn shown_of(s: windows::WindowState) -> WindowShown {
    match s {
        windows::WindowState::Normal => WindowShown::Normal,
        windows::WindowState::Maximized => WindowShown::Maximized,
        windows::WindowState::Fullscreen => WindowShown::Fullscreen,
    }
}

fn parts_of(p: Parts) -> windows::Parts {
    let mut out = windows::Parts::default();
    for (bit, part) in [
        (Parts::WORKSPACE, windows::Parts::WORKSPACE),
        (Parts::MONITOR, windows::Parts::MONITOR),
        (Parts::STATE, windows::Parts::STATE),
        (Parts::SIZE, windows::Parts::SIZE),
        (Parts::FLOATING, windows::Parts::FLOATING),
        (Parts::POSITION, windows::Parts::POSITION),
    ] {
        if p.has(bit) {
            out |= part;
        }
    }
    out
}

/// A window as a plugin sees it: no title and no folder.
fn info_of(s: WindowSnapshot) -> windows::WindowInfo {
    windows::WindowInfo {
        id: s.id.0,
        kind: if s.session {
            windows::WindowKind::Session
        } else {
            windows::WindowKind::Plain
        },
        name: sanitize::line(&s.name, 128),
        tabs: s.tabs,
        panes: s.panes.iter().map(|p| p.0).collect(),
        columns: s.columns,
        rows: s.rows,
        state: state_of(s.state),
        monitor: s.monitor.filter(|m| lay::valid_place_name(m)),
        workspace: s.workspace.filter(|w| lay::valid_place_name(w)),
        focused: s.focused,
    }
}

/// A window event as the plugin's handler gets it.
pub(crate) fn guest_event(e: WindowEvent) -> windows_guest::WindowEvent {
    match e {
        WindowEvent::Opened(w) => windows_guest::WindowEvent::Opened(w.0),
        WindowEvent::Closed(w) => windows_guest::WindowEvent::Closed(w.0),
        WindowEvent::Changed(w) => windows_guest::WindowEvent::Changed(w.0),
        WindowEvent::Focused(w) => windows_guest::WindowEvent::Focused(w.0),
        WindowEvent::RestoreAvailable(n) => windows_guest::WindowEvent::RestoreAvailable(n),
    }
}

/// Checks where a plugin wants a window.
fn want_of(p: &windows::Placement) -> R<WindowWant> {
    for name in [&p.workspace, &p.monitor].into_iter().flatten() {
        if !lay::valid_place_name(name) {
            return Err(Error::Invalid(PLACE_RULE.into()));
        }
    }
    let size = match (p.columns, p.rows) {
        (None, None) => None,
        (Some(c), Some(r)) => {
            if !(2..=MAX_COLUMNS).contains(&c) || !(1..=MAX_ROWS).contains(&r) {
                return Err(Error::Invalid(
                    "a size is 2 to 1000 columns and 1 to 500 rows".into(),
                ));
            }
            match (u16::try_from(c), u16::try_from(r)) {
                (Ok(c), Ok(r)) => Some((c, r)),
                _ => {
                    return Err(Error::Invalid(
                        "a size is 2 to 1000 columns and 1 to 500 rows".into(),
                    ));
                }
            }
        }
        _ => {
            return Err(Error::Invalid("columns and rows are given together".into()));
        }
    };
    if let Some((x, y)) = p.position
        && (x.abs() > MAX_POSITION || y.abs() > MAX_POSITION)
    {
        return Err(Error::Invalid(
            "a position is between -100000 and 100000 each way".into(),
        ));
    }
    Ok(WindowWant {
        workspace: p.workspace.clone(),
        monitor: p.monitor.clone(),
        state: p.state.map(shown_of),
        size,
        floating: p.floating,
        position: p.position,
    })
}

/// Checks a folder a program is to start in: absolute, and a folder of
/// this computer that exists (a new window runs its panes here). The
/// refusal names the folder.
fn folder_of(cwd: Option<&str>) -> R<Option<PathBuf>> {
    let Some(cwd) = cwd else { return Ok(None) };
    crate::ctx::open_folder_check(cwd, true)?;
    Ok(Some(Path::new(cwd).to_path_buf()))
}

impl PluginCtx {
    /// The capability a call about windows needs, checked before anything
    /// else: `windows.read`, `windows.manage` and `sessions.create` are
    /// never asked for at first use, so anything but a grant is a refusal.
    fn window_need(&mut self, cap: Capability) -> R<()> {
        match self.shared.grants.check(&cap) {
            Check::Granted => Ok(()),
            Check::Denied(name) => {
                self.shared.env.tally.denied(&self.shared.id, cap.name());
                Err(Error::Denied(name))
            }
            Check::Ask => Err(Error::Denied(cap.to_string())),
        }
    }

    fn window_limit(&self, limit: Limit) -> R<()> {
        if self.shared.ext.windows.allow(limit, Instant::now()) {
            Ok(())
        } else {
            Err(Error::Limited)
        }
    }

    /// Files a call for the UI thread and waits for its answer. With
    /// `token`, the caller made the token (to find a late answer).
    fn window_call(&mut self, token: u64, call: WindowCall, wait: Duration) -> R<WindowAnswer> {
        let env = self.shared.env.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        lock(&env.window_replies).insert(token, tx);
        if !env.requests.push_window(&self.shared.id, token, call) {
            lock(&env.window_replies).remove(&token);
            return Err(Error::Limited);
        }
        let start = Instant::now();
        let reply = rx.recv_timeout(wait);
        lock(&env.window_replies).remove(&token);
        self.extend(start.elapsed());
        match reply {
            Ok(Ok(answer)) => Ok(answer),
            Ok(Err(e)) => Err(error_of(e)),
            Err(_) => Err(Error::Other("the window did not answer".into())),
        }
    }

    /// The settings folder and the home folder the user's layouts are
    /// found with.
    fn layout_folders(&self) -> R<(PathBuf, PathBuf)> {
        if let Some(f) = lock(&self.shared.env.layout_folders).clone() {
            return Ok(f);
        }
        crabitty_core::instance::layouts::Folders::from_env()
            .map(|f| (f.config, f.home))
            .ok_or_else(|| Error::Other("the folder of the layouts was not found".into()))
    }

    /// Asks the user before a plugin opens a layout that starts programs.
    /// No answer is a no.
    fn ask_layout(&mut self, name: &str, programs: usize) -> bool {
        let id = self.shared.env.next_id();
        let (tx, rx) = std::sync::mpsc::channel();
        lock(&self.shared.pending_confirms).insert(id, tx);
        let plugin = sanitize::line(&self.shared.name, 64);
        let starts = if programs == 1 {
            "It starts 1 program".to_owned()
        } else {
            format!("It starts {programs} programs")
        };
        self.request(PluginRequest::Confirm {
            plugin: self.shared.id.clone(),
            prompt: id,
            window: None,
            request: ConfirmRequest {
                title: sanitize::line(&format!("Open the layout {name}?"), 128),
                detail: format!(
                    "The plugin {plugin} asks to open your saved layout {name}. {starts} on \
                     this computer."
                ),
                accept: "Open".into(),
                destructive: false,
            },
        });
        let start = Instant::now();
        let answer = rx.recv_timeout(UI_WAIT).unwrap_or(false);
        lock(&self.shared.pending_confirms).remove(&id);
        self.extend(start.elapsed());
        answer
    }
}

impl windows::Host for PluginCtx {
    fn list_windows(&mut self) -> R<Vec<windows::WindowInfo>> {
        self.window_need(Capability::WindowsRead)?;
        self.no_ui()?;
        self.window_limit(Limit::List)?;
        Ok(self
            .shared
            .env
            .panes
            .windows()
            .into_iter()
            .map(info_of)
            .collect())
    }

    fn can_place(&mut self) -> R<windows::PlaceSupport> {
        self.window_need(Capability::WindowsRead)?;
        self.no_ui()?;
        self.window_limit(Limit::Support)?;
        let token = self.shared.env.next_id();
        match self.window_call(token, WindowCall::Support, OPEN_WAIT)? {
            WindowAnswer::Support(s) => Ok(windows::PlaceSupport {
                desktop: sanitize::line(&s.desktop, 64),
                read: parts_of(s.read),
                set_before_show: parts_of(s.before_show),
                set_after_show: parts_of(s.after_show),
                note: sanitize::line(&s.note, 256),
            }),
            _ => Err(unexpected()),
        }
    }

    fn open_window(&mut self, request: windows::OpenWindowRequest) -> R<windows::Opened> {
        self.window_need(Capability::WindowsManage)?;
        self.no_ui()?;
        let want = match &request.want {
            Some(p) => want_of(p)?,
            None => WindowWant::default(),
        };
        if let Some(s) = &request.session {
            if request.launch.is_some() || request.cwd.is_some() {
                return Err(Error::Invalid(
                    "a window that shows a session starts no program and has no folder".into(),
                ));
            }
            if !lay::valid_layout_name(s) {
                return Err(Error::Invalid(NAME_RULE.into()));
            }
        }
        let (profile, argv, exe) = match request.launch {
            None => (None, Vec::new(), None),
            Some(windows::Launch::Profile(p)) => {
                if !sanitize::valid_id(&p, 200) {
                    return Err(Error::Invalid("bad profile name".into()));
                }
                (Some(p), Vec::new(), None)
            }
            Some(windows::Launch::Argv(argv)) => {
                if argv.is_empty()
                    || argv.len() > 256
                    || argv.iter().any(|a| a.contains('\0') || a.len() > 4096)
                {
                    return Err(Error::Invalid("argv: 1 to 256 arguments, no NUL".into()));
                }
                let base = Path::new(&argv[0])
                    .file_name()
                    .and_then(|n| n.to_str())
                    .ok_or_else(|| Error::Invalid("bad executable".into()))?
                    .to_owned();
                // The same check `terminal.open` makes for a program.
                match self.shared.grants.pane_open(Some(&base)) {
                    Check::Granted => {}
                    Check::Denied(n) => return Err(Error::Denied(n)),
                    Check::Ask => return Err(Error::Denied("pane.open".into())),
                }
                (None, argv, Some(base))
            }
        };
        let cwd = folder_of(request.cwd.as_deref())?;
        if !self.shared.ext.windows.begin_open(Instant::now()) {
            return Err(Error::Limited);
        }
        self.used("windows.manage", "open-window");
        if let Some(exe) = &exe {
            self.used("pane.open", exe);
        }
        let asked = want.asked();
        let shows_session = request.session.is_some();
        let token = self.shared.env.next_id();
        let call = WindowCall::Open {
            profile,
            argv,
            session: request.session,
            cwd,
            want,
        };
        let state = self.shared.clone();
        match self.window_call(token, call, OPEN_WAIT) {
            Ok(WindowAnswer::Opened {
                window,
                pane,
                placed,
            }) => {
                state.ext.windows.end_open(Some(window.0));
                // A pane the plugin started is its own; a session's pane
                // is not.
                if !shows_session {
                    lock(&state.owned_panes).insert(pane.0);
                }
                Ok(windows::Opened {
                    window: window.0,
                    pane: pane.0,
                    // Only what was asked for and the shell confirmed.
                    placed: parts_of(Parts(placed.0 & asked.0)),
                })
            }
            Ok(_) => {
                state.ext.windows.end_open(None);
                Err(unexpected())
            }
            Err(Error::Other(m)) if m == "the window did not answer" => {
                // The window may still open: it stays counted until the
                // shell answers.
                state.ext.windows.open_late(token);
                Err(Error::Other(m))
            }
            Err(e) => {
                state.ext.windows.end_open(None);
                Err(e)
            }
        }
    }

    fn place(&mut self, window: u64, want: windows::Placement) -> R<windows::Parts> {
        self.window_need(Capability::WindowsManage)?;
        self.no_ui()?;
        let want = want_of(&want)?;
        self.window_limit(Limit::Place)?;
        if !self
            .shared
            .env
            .panes
            .windows()
            .iter()
            .any(|w| w.id.0 == window)
        {
            return Err(Error::Gone);
        }
        let asked = want.asked();
        if asked == Parts(0) {
            return Ok(windows::Parts::default());
        }
        self.used("windows.manage", "place");
        let token = self.shared.env.next_id();
        let call = WindowCall::Place {
            window: WindowId(window),
            want,
        };
        match self.window_call(token, call, OPEN_WAIT)? {
            WindowAnswer::Placed(done) => Ok(parts_of(Parts(done.0 & asked.0))),
            _ => Err(unexpected()),
        }
    }

    fn restore_pending(&mut self) -> R<u32> {
        self.window_need(Capability::WindowsRead)?;
        self.no_ui()?;
        self.window_limit(Limit::Pending)?;
        let token = self.shared.env.next_id();
        match self.window_call(token, WindowCall::RestorePending, OPEN_WAIT)? {
            WindowAnswer::Count(n) => Ok(n),
            _ => Err(unexpected()),
        }
    }

    fn restore(&mut self) -> R<u32> {
        self.window_need(Capability::WindowsManage)?;
        self.no_ui()?;
        self.window_limit(Limit::Restore)?;
        self.used("windows.manage", "restore");
        let token = self.shared.env.next_id();
        match self.window_call(token, WindowCall::Restore, OPEN_WAIT)? {
            WindowAnswer::Count(n) => Ok(n),
            _ => Err(unexpected()),
        }
    }

    fn list_layouts(&mut self) -> R<Vec<windows::LayoutInfo>> {
        self.window_need(Capability::WindowsRead)?;
        self.no_ui()?;
        self.window_limit(Limit::Layouts)?;
        let (config, home) = self.layout_folders()?;
        let listed = lay::list_user_layouts(&config, &home)
            .map_err(|_| Error::Other("the folder of the layouts cannot be read".into()))?;
        let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        Ok(listed
            .into_iter()
            .filter(|l| name_ok(&l.name))
            .filter_map(|l| {
                let s = l.summary.ok()?;
                Some(windows::LayoutInfo {
                    name: l.name,
                    windows: count(s.windows),
                    panes: count(s.panes),
                    programs: count(s.programs),
                })
            })
            .collect())
    }

    fn apply_layout(&mut self, name: String) -> R<u32> {
        self.window_need(Capability::WindowsManage)?;
        self.no_ui()?;
        // A name, never a path: nothing but a checked name is joined to
        // the layouts folder.
        if !name_ok(&name) {
            return Err(Error::Invalid(NAME_RULE.into()));
        }
        self.window_limit(Limit::Apply)?;
        let (config, home) = self.layout_folders()?;
        let path = lay::user_layout_path(&config, &name)
            .ok_or_else(|| Error::Invalid(NAME_RULE.into()))?;
        if std::fs::symlink_metadata(&path).is_err() {
            return Err(Error::Gone);
        }
        let unreadable = || Error::Other("the layout cannot be read".into());
        // Read once: these bytes are counted, asked about and hashed.
        let bytes = lay::read_layout_file(&path).map_err(|_| unreadable())?;
        let dir = lay::user_layouts_dir(&config);
        let source = lay::LayoutSource {
            kind: lay::LayoutKind::User,
            file: &path,
            folder: &dir,
            home: &home,
        };
        let summary = lay::parse_layout(&bytes, &source)
            .map_err(|_| unreadable())?
            .layout
            .summary();
        if summary.programs > 0
            && self.shared.trust != TrustLevel::Bundled
            && !self.ask_layout(&name, summary.programs)
        {
            return Err(Error::Cancelled);
        }
        let file_hash = crabitty_config::layout_trust::sha256(&bytes);
        self.used("windows.manage", "apply-layout");
        let token = self.shared.env.next_id();
        match self.window_call(
            token,
            WindowCall::ApplyLayout { path, file_hash },
            LAYOUT_WAIT,
        )? {
            WindowAnswer::Count(n) => Ok(n),
            _ => Err(unexpected()),
        }
    }

    fn save_layout(&mut self, name: String, overwrite: bool) -> R<()> {
        self.window_need(Capability::WindowsManage)?;
        self.no_ui()?;
        if !name_ok(&name) {
            return Err(Error::Invalid(NAME_RULE.into()));
        }
        self.window_limit(Limit::Save)?;
        let (config, home) = self.layout_folders()?;
        let dir = lay::user_layouts_dir(&config);
        let file_name = format!("{name}.toml");
        let file = dir.join(&file_name);
        let exists = || Error::Invalid("a layout with this name exists already".into());
        if !overwrite && std::fs::symlink_metadata(&file).is_ok() {
            return Err(exists());
        }
        let token = self.shared.env.next_id();
        let text = match self.window_call(token, WindowCall::LayoutText, OPEN_WAIT)? {
            WindowAnswer::LayoutText(t) => t,
            _ => return Err(unexpected()),
        };
        // What the command line checks before it writes, and one thing
        // more: the file starts no program, whatever the shell gave.
        let refused = || Error::Other("the open windows cannot be saved as a layout".into());
        if text.len() > lay::MAX_FILE_BYTES
            || !text.chars().all(|c| c == '\n' || !lay::is_never_raw(c))
        {
            return Err(refused());
        }
        let source = lay::LayoutSource {
            kind: lay::LayoutKind::User,
            file: &file,
            folder: &dir,
            home: &home,
        };
        let parsed = lay::parse_layout(text.as_bytes(), &source).map_err(|_| refused())?;
        if parsed.layout.summary().programs > 0 {
            return Err(refused());
        }
        self.used("windows.manage", "save-layout");
        match lay::write_layout_file(&dir, &file_name, text.as_bytes(), overwrite) {
            Ok(true) => Ok(()),
            Ok(false) => Err(exists()),
            Err(_) => Err(Error::Other("the layout could not be written".into())),
        }
    }
}

impl sessions2::Host for PluginCtx {
    fn create_session(&mut self, request: sessions2::CreateRequest) -> R<String> {
        self.window_need(Capability::SessionsCreate)?;
        if !name_ok(&request.name) {
            return Err(Error::Invalid(NAME_RULE.into()));
        }
        if !sanitize::valid_id(&request.profile, 200) {
            return Err(Error::Invalid("bad profile name".into()));
        }
        folder_of(request.cwd.as_deref())?;
        self.window_limit(Limit::Create)?;
        // Not built yet: the host has no way to start a session without a
        // window. The checks above are the ones the call will keep.
        Err(Error::Unsupported(
            "starting a session without a window is not available in this version".into(),
        ))
    }
}
