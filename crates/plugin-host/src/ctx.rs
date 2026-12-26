//! The store data of one plugin instance and the host side of every
//! interface of the `plugin` world (spec 6.3), each call checked against
//! the plugin's grants (spec 7), rate-limited where the spec says, and
//! recorded in the capability log.

use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_config::ActionRef;
use crabitty_core::ConfirmRequest;
use crabitty_core::layout::{PaneId, WindowId};
use crabitty_core::plugins::{
    FieldKind, FormField, PaneAccessError, PaneOpenError, PaneSnapshot, PanelContent, PanelModel,
    PanelRow, PluginRequest, Tone,
};
use crabitty_plugin_api::index::{CachedEntry, CachedProfile};
use crabitty_plugin_api::{Capability, TrustLevel};
use wasmtime::component::{Linker, ResourceTable};

use crate::bindings::plugin::crabitty::plugin::{
    clipboard, events, files, log, net, palette, profiles, secrets, settings, storage, terminal,
    timers, types, ui,
};
use crate::caps::Check;
use crate::env::{PluginShared, lock};
use crate::hostloop::HostMsg;
use crate::limits::StoreLimiter;
use crate::sanitize;
use crate::storage::StorageError;

type Error = types::Error;
type R<T> = Result<T, Error>;

/// Longest a host call waits for the user (first-use prompt) or for the
/// UI thread (opening a pane); the call's deadline is extended by the
/// time waited.
pub const UI_WAIT: Duration = Duration::from_secs(60);
/// Longest wait for the UI thread to open a pane.
pub const OPEN_WAIT: Duration = Duration::from_secs(5);
/// Longest wait for the session daemon's outcome of a write: well beyond
/// the time the access log has to take its record (2 s), so that the
/// daemon always decides first.
pub const SEND_WAIT: Duration = Duration::from_secs(10);
/// Most timers per plugin.
pub const MAX_TIMERS: usize = 16;
/// Shortest timer.
pub const MIN_TIMER_MS: u32 = 100;
/// Most text sent to a pane per call.
pub const MAX_SEND: usize = 64 << 10;
/// Most rows read per call.
pub const MAX_ROWS: u32 = 1000;
/// Most bytes read per call.
pub const MAX_ROW_BYTES: usize = 1 << 20;
/// Largest file read through `files`.
pub const MAX_FILE: u64 = 64 << 20;
/// Largest clipboard text.
pub const MAX_CLIPBOARD: usize = 1 << 20;
/// How long the high-risk indicator stays lit after a use.
pub const INDICATOR: Duration = Duration::from_secs(10);

/// Whether a use of the high-risk capability `cap` lights the on-screen
/// indicator. The one rule for host calls and event delivery: a bundled
/// plugin using a capability its own manifest declares does not (it ships
/// with the application, and a light on every command teaches users to
/// ignore it); every other use does, whatever the trust level. Only the
/// indicator depends on this: the capability log and the capability-use
/// tally record every use before it is asked. A running recording of a
/// pane's output is not asked: the host loop keeps the indicator lit for
/// as long as any plugin records, bundled or not.
pub fn lights_indicator(trust: TrustLevel, declared: &[Capability], cap: &str) -> bool {
    !(trust == TrustLevel::Bundled && declared.iter().any(|c| c.name() == cap))
}

impl PluginShared {
    /// Lights the indicator for a use of `cap` if [`lights_indicator`]
    /// says so (the caller has already recorded the use).
    pub(crate) fn light_indicator(&self, cap: &str) {
        if lights_indicator(self.trust, &self.manifest.capabilities, cap) {
            let _ = self.env.tx.send(HostMsg::HighRisk {
                plugin: self.id.clone(),
                generation: self.generation,
                capability: cap.to_owned(),
            });
        }
    }
}

/// The data of one plugin's `Store`.
pub struct PluginCtx {
    pub(crate) shared: Arc<PluginShared>,
    pub(crate) table: ResourceTable,
    pub(crate) clock_base: Instant,
    pub(crate) limiter: StoreLimiter,
    pub(crate) deadline: Instant,
    pub(crate) timed_out: bool,
}

impl std::fmt::Debug for PluginCtx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginCtx")
            .field("plugin", &self.shared.id)
            .finish_non_exhaustive()
    }
}

impl PluginCtx {
    /// Data for a new store.
    pub fn new(shared: Arc<PluginShared>) -> Self {
        let memory = shared.limits.memory;
        Self {
            shared,
            table: ResourceTable::new(),
            clock_base: Instant::now(),
            limiter: StoreLimiter::new(memory),
            deadline: Instant::now() + crate::runtime::LIFECYCLE_TIMEOUT,
            timed_out: false,
        }
    }

    /// When the current call must end.
    pub fn call_deadline(&self) -> Instant {
        self.deadline
    }

    /// Moves the deadline by time the call spent waiting for the user or
    /// the UI thread (that time is not the plugin's).
    pub(crate) fn extend(&mut self, waited: Duration) {
        self.deadline += waited;
    }

    pub(crate) fn id(&self) -> &str {
        &self.shared.id
    }

    pub(crate) fn used(&self, cap: &str, target: &str) {
        self.shared
            .env
            .services
            .capability_log
            .record(&self.shared.id, cap, target);
    }

    /// Records a use of a capability with an indicator (spec 7.2): the
    /// host thread lights the indicator for [`INDICATOR`] (unless
    /// [`lights_indicator`] says this use does not).
    pub(crate) fn used_high(&self, cap: &str, target: &str) {
        self.used(cap, target);
        let now = Instant::now();
        let mut last = lock(&self.shared.last_high_risk);
        if last.is_none_or(|t| now.saturating_duration_since(t) > Duration::from_secs(1)) {
            *last = Some(now);
            self.shared.light_indicator(cap);
        }
    }

    /// UI interfaces in the session daemon answer `unsupported`
    /// (remote-sessions spec 16.1): a plugin that needs UI pairs a daemon
    /// part with a GUI part over a plugin channel.
    pub(crate) fn no_ui(&self) -> R<()> {
        if self.shared.env.mode.is_headless() {
            return Err(Error::Unsupported(
                "not available in the session daemon (no user interface)".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn rate(&self) -> R<()> {
        if lock(&self.shared.ui_limiter).allow() {
            Ok(())
        } else {
            Err(Error::Limited)
        }
    }

    pub(crate) fn request(&self, r: PluginRequest) {
        self.shared.env.requests.push(r);
    }

    /// Checks a capability without scope, asking at first use.
    pub(crate) fn need(&mut self, cap: Capability) -> R<()> {
        match self.shared.grants.check(&cap) {
            Check::Granted => Ok(()),
            Check::Denied(name) => {
                self.shared.env.tally.denied(&self.shared.id, cap.name());
                Err(Error::Denied(name))
            }
            Check::Ask => {
                let allowed = self.ask_first_use(&cap);
                self.shared.grants.answer(&cap, allowed);
                if allowed {
                    Ok(())
                } else {
                    Err(Error::Denied(cap.to_string()))
                }
            }
        }
    }

    /// The first-use prompt (spec 7.1): a confirm dialog through the UI
    /// thread; the worker waits for the answer (at most [`UI_WAIT`]).
    fn ask_first_use(&mut self, cap: &Capability) -> bool {
        let id = self.shared.env.next_id();
        let (tx, rx) = std::sync::mpsc::channel();
        lock(&self.shared.pending_confirms).insert(id, tx);
        let what = match cap {
            Capability::ClipboardRead => "read the clipboard".to_owned(),
            other => format!("use {other}"),
        };
        self.request(PluginRequest::Confirm {
            plugin: self.shared.id.clone(),
            prompt: id,
            window: None,
            request: ConfirmRequest {
                title: sanitize::line(&format!("Allow {} to {what}?", self.shared.name), 128),
                detail: "The plugin asks once per session. Plugins you do not trust should not \
                         see your clipboard."
                    .into(),
                accept: "Allow".into(),
                destructive: false,
            },
        });
        let start = Instant::now();
        let answer = rx.recv_timeout(UI_WAIT).unwrap_or(false);
        lock(&self.shared.pending_confirms).remove(&id);
        self.extend(start.elapsed());
        answer
    }

    pub(crate) fn snapshot(&self, pane: u64) -> R<PaneSnapshot> {
        self.shared
            .env
            .panes
            .panes()
            .into_iter()
            .find(|p| p.pane.0 == pane)
            .ok_or(Error::Gone)
    }

    /// A pane's facts for the plugin.
    pub(crate) fn pane_info(&self, p: PaneSnapshot) -> terminal::PaneInfo {
        let own = lock(&self.shared.owned_panes).contains(&p.pane.0);
        pane_info(p, own)
    }

    fn action_ref(&self, spec: &str) -> R<ActionRef> {
        let (name, arg) = match spec.split_once(':') {
            Some((n, a)) => (n, Some(a)),
            None => (spec, None),
        };
        if self.shared.manifest.action(name).is_none() {
            return Err(Error::Invalid(format!(
                "{name:?} is not an action of this plugin"
            )));
        }
        let full = match arg {
            Some(a) => format!("{}.{name}:{a}", self.id()),
            None => format!("{}.{name}", self.id()),
        };
        ActionRef::parse(&full).map_err(|e| Error::Invalid(e.to_string()))
    }
}

/// [`PaneSnapshot`] to the WIT record.
pub fn pane_info(p: PaneSnapshot, own: bool) -> terminal::PaneInfo {
    terminal::PaneInfo {
        id: p.pane.0,
        tab: p.tab.0,
        window: p.window.0,
        title: p.title,
        cwd: p.cwd,
        foreground: p.foreground,
        profile: p.profile,
        rows: p.rows,
        cols: p.cols,
        focused: p.focused,
        integrated: p.integrated,
        opened_by_caller: own,
    }
}

fn storage_err(e: StorageError) -> Error {
    match e {
        StorageError::Invalid(m) => Error::Invalid(m),
        StorageError::Gone => Error::Gone,
        StorageError::Quota => Error::Quota,
        StorageError::Io(m) => Error::Other(m),
    }
}

fn tone(t: ui::Tone) -> Tone {
    match t {
        ui::Tone::Normal => Tone::Normal,
        ui::Tone::Accent => Tone::Accent,
        ui::Tone::Warning => Tone::Warning,
        ui::Tone::Error => Tone::Error,
    }
}

fn buttons(list: Vec<ui::Button>, max: usize) -> R<Vec<(String, String, Tone)>> {
    if list.len() > max {
        return Err(Error::Invalid(format!("at most {max} buttons")));
    }
    list.into_iter()
        .map(|b| {
            if !sanitize::valid_id(&b.id, 64) {
                return Err(Error::Invalid("button ids are 1 to 64 bytes".into()));
            }
            Ok((b.id, sanitize::line(&b.label, 32), tone(b.tone)))
        })
        .collect()
}

impl types::Host for PluginCtx {}

impl log::Host for PluginCtx {
    fn write(&mut self, level: types::LogLevel, message: String) {
        let level = match level {
            types::LogLevel::Trace => "trace",
            types::LogLevel::Debug => "debug",
            types::LogLevel::Info => "info",
            types::LogLevel::Warn => "warn",
            types::LogLevel::Error => "error",
        };
        self.shared.log.write(level, &message);
    }
}

impl terminal::Host for PluginCtx {
    fn list_panes(&mut self) -> R<Vec<terminal::PaneInfo>> {
        self.need(Capability::TerminalInfo)?;
        self.used("terminal.info", "");
        Ok(self
            .shared
            .env
            .panes
            .panes()
            .into_iter()
            .map(|p| self.pane_info(p))
            .collect())
    }

    fn pane(&mut self, id: u64) -> R<terminal::PaneInfo> {
        self.need(Capability::TerminalInfo)?;
        self.used("terminal.info", &id.to_string());
        let p = self.snapshot(id)?;
        Ok(self.pane_info(p))
    }

    fn read_rows(&mut self, pane: u64, start: u32, count: u32) -> R<Vec<String>> {
        self.need(Capability::ScrollbackRead)?;
        if count > MAX_ROWS {
            return Err(Error::Invalid(format!("at most {MAX_ROWS} rows per call")));
        }
        self.used_high("scrollback.read", &pane.to_string());
        let rows = self
            .shared
            .env
            .panes
            .read_rows(PaneId(pane), start, count, MAX_ROW_BYTES)
            .map_err(|e| match e {
                PaneAccessError::Gone => Error::Gone,
                PaneAccessError::TooLarge => Error::Invalid("over 1 MiB".into()),
                PaneAccessError::NotImplemented => {
                    Error::Unsupported("reading panes is not available yet".into())
                }
            })?;
        // Read, and not yet the plugin's: the panes are told (the session
        // daemon's access log).
        self.shared
            .env
            .panes
            .rows_read(&self.shared.id, PaneId(pane), &rows);
        Ok(rows)
    }

    fn send_text(&mut self, pane: u64, text: String, mode: terminal::SendMode) -> R<()> {
        let own = lock(&self.shared.owned_panes).contains(&pane);
        match self.shared.grants.pty_write(own) {
            Check::Granted => {}
            Check::Denied(n) => return Err(Error::Denied(n)),
            Check::Ask => return Err(Error::Denied("pty.write".into())),
        }
        if text.len() > MAX_SEND {
            return Err(Error::Invalid("at most 64 KiB per call".into()));
        }
        self.snapshot(pane)?;
        if !self.shared.env.panes.writable(PaneId(pane)) {
            // A read-only session attachment takes no input from anyone
            // (remote-sessions spec 7.3); the plugin is told, not the core.
            return Err(Error::Denied(
                "pty.write: the pane's session is attached read-only".into(),
            ));
        }
        self.rate()?;
        self.used_high("pty.write", &pane.to_string());
        let paste = matches!(mode, terminal::SendMode::Paste);
        if !self.shared.env.mode.is_headless() {
            self.request(PluginRequest::SendText {
                plugin: self.shared.id.clone(),
                pane: PaneId(pane),
                text,
                paste,
                reply: None,
            });
            return Ok(());
        }
        // The session daemon logs the write before it makes it, and can
        // refuse it (the pane ended, the log cannot take the record): the
        // call waits for its outcome, so that a write that was not made is
        // never reported as made. The host never sends it again.
        let token = self.shared.env.next_id();
        let (tx, rx) = std::sync::mpsc::channel();
        lock(&self.shared.env.send_replies).insert(token, tx);
        self.request(PluginRequest::SendText {
            plugin: self.shared.id.clone(),
            pane: PaneId(pane),
            text,
            paste,
            reply: Some(token),
        });
        let start = Instant::now();
        let reply = rx.recv_timeout(SEND_WAIT);
        lock(&self.shared.env.send_replies).remove(&token);
        self.extend(start.elapsed());
        match reply {
            Ok(Ok(())) => Ok(()),
            Ok(Err(why)) => Err(Error::Denied(format!("pty.write: {why}"))),
            Err(_) => Err(Error::Other(
                "pty.write: the session daemon did not answer".into(),
            )),
        }
    }

    fn open(&mut self, request: terminal::OpenRequest) -> R<u64> {
        let exe = match &request.argv {
            Some(argv) => {
                check_argv(argv)?;
                Some(self.program_name(&argv[0])?)
            }
            None if request.profile.is_some() => None,
            None => return Err(Error::Invalid("needs a profile or argv".into())),
        };
        match self.shared.grants.pane_open(exe.as_deref()) {
            Check::Granted => {}
            Check::Denied(n) => return Err(Error::Denied(n)),
            Check::Ask => return Err(Error::Denied("pane.open".into())),
        }
        if let Some(cwd) = &request.cwd {
            open_folder_check(cwd, self.shared.env.mode.is_headless())?;
        }
        if let Some(p) = &request.profile
            && !sanitize::valid_id(p, 200)
        {
            return Err(Error::Invalid("bad profile name".into()));
        }
        self.open_pane(request, false)
    }

    fn focus(&mut self, pane: u64) -> R<()> {
        self.need(Capability::TerminalInfo)?;
        self.snapshot(pane)?;
        self.rate()?;
        self.used("terminal.info", &pane.to_string());
        self.request(PluginRequest::Focus(PaneId(pane)));
        Ok(())
    }
}

impl PluginCtx {
    /// The base name of the program an argv starts, for the grant.
    /// `pane.open` names programs, and a plugin that does not come with
    /// the terminal may pass a name only, found on the person's `PATH`: a
    /// path could name a file of the plugin's own (its program, or one it
    /// wrote into its data folder), which would then run outside its box.
    /// A refused path is logged.
    pub(crate) fn program_name(&self, argv0: &str) -> R<String> {
        if self.shared.trust != TrustLevel::Bundled && !is_program_name(argv0) {
            self.shared.env.services.capability_log.denied(
                &self.shared.id,
                "pane.open",
                &logged_program(argv0),
            );
            return Err(Error::Invalid(PROGRAM_RULE.into()));
        }
        std::path::Path::new(argv0)
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_owned)
            .ok_or_else(|| Error::Invalid("bad executable".into()))
    }

    /// Asks the window (or the session daemon) for the pane of a checked
    /// request and waits for its answer. `own`: the program is the
    /// plugin's own (`own-program.open`).
    pub(crate) fn open_pane(&mut self, request: terminal::OpenRequest, own: bool) -> R<u64> {
        self.rate()?;
        let token = self.shared.env.next_id();
        let (tx, rx) = std::sync::mpsc::channel();
        lock(&self.shared.env.open_replies).insert(token, tx);
        // The program as given, so that a path is seen in the log.
        let program = request.argv.as_ref().and_then(|a| a.first());
        self.used(
            "pane.open",
            &program.map_or_else(String::new, |p| logged_program(p)),
        );
        self.request(PluginRequest::OpenPane {
            plugin: self.shared.id.clone(),
            token,
            profile: request.profile,
            argv: request.argv,
            cwd: request.cwd,
            window: request.window.map(WindowId),
            placement: match request.placement {
                terminal::Placement::NewTab => 0,
                terminal::Placement::SplitRight => 1,
                terminal::Placement::SplitDown => 2,
                terminal::Placement::NewWindow => 3,
            },
            own,
        });
        let start = Instant::now();
        let reply = rx.recv_timeout(OPEN_WAIT);
        lock(&self.shared.env.open_replies).remove(&token);
        self.extend(start.elapsed());
        match reply {
            Ok(Ok(pane)) => {
                lock(&self.shared.owned_panes).insert(pane);
                Ok(pane)
            }
            Ok(Err(why)) => Err(open_error(&why)),
            Err(_) => Err(Error::Other("the window did not answer".into())),
        }
    }
}

/// What a plugin is told when it names a program by a path.
pub(crate) const PROGRAM_RULE: &str =
    "the program must be a name without a folder; it is looked up on the user's PATH";

/// Most characters of a program as the capability log keeps it.
const LOGGED_PROGRAM: usize = 1024;

/// `argv[0]` as the capability log keeps it: as given, on one line.
pub(crate) fn logged_program(argv0: &str) -> String {
    sanitize::line(argv0, LOGGED_PROGRAM)
}

/// Whether `argv0` is a program's name and nothing else, on every system:
/// no path separator, no drive, no leading dot.
pub(crate) fn is_program_name(argv0: &str) -> bool {
    !argv0.is_empty() && !argv0.starts_with('.') && !argv0.contains(['/', '\\', ':'])
}

/// Whether the variable `name` decides which file a program's name starts,
/// or what the system's loader puts into it.
fn picks_the_program(name: &str) -> bool {
    matches!(name, "PATH" | "PATHEXT") || name.starts_with("LD_") || name.starts_with("DYLD_")
}

/// Whether a plugin of `trust` may contribute a profile that starts `argv`
/// with `env`: any for a bundled one; for others a name only, and no
/// variable that would make the name start another file.
pub(crate) fn may_start(trust: TrustLevel, argv: &[String], env: &[(String, String)]) -> bool {
    trust == TrustLevel::Bundled
        || (argv.first().is_some_and(|a| is_program_name(a))
            && !env.iter().any(|(k, _)| picks_the_program(k)))
}

/// The bounds of an argument vector.
pub(crate) fn check_argv(argv: &[String]) -> R<()> {
    if argv.is_empty()
        || argv.len() > 256
        || argv.iter().any(|a| a.contains('\0') || a.len() > 4096)
    {
        return Err(Error::Invalid("argv: 1 to 256 arguments, no NUL".into()));
    }
    Ok(())
}

/// What a plugin's `terminal.open` is told when no pane opened: a refused
/// folder as `invalid`, anything else as `other`, with the reason cleaned
/// and cut as text from the window always is (an empty reason: the
/// sentence a window without one gives).
pub(crate) fn open_error(why: &PaneOpenError) -> Error {
    let text = sanitize::line(why.text(), 256);
    match why {
        PaneOpenError::Invalid(_) => Error::Invalid(text),
        PaneOpenError::Other(_) if text.trim().is_empty() => Error::Other(OPEN_FAILED.into()),
        PaneOpenError::Other(_) => Error::Other(text),
    }
}

/// Why a pane did not open, when the window gave no reason.
pub(crate) const OPEN_FAILED: &str = "the pane could not be opened";

/// The folder of a `terminal.open`, checked before the request leaves the
/// host. The session daemon's host (`headless`) starts panes on this
/// computer: the folder must exist here. A window's host cannot tell
/// where the window's panes run (a session window may show another
/// computer's), so it checks the form only and the window checks the
/// folder where its panes run.
pub(crate) fn open_folder_check(cwd: &str, headless: bool) -> R<()> {
    let path = std::path::Path::new(cwd);
    let named = !cwd.is_empty() && cwd.len() <= 4096 && !cwd.chars().any(char::is_control);
    let ok = named
        && if headless {
            path.is_absolute() && path.is_dir()
        } else {
            path.is_absolute() || crabitty_core::plugins::folder_is_absolute_anywhere(cwd)
        };
    if ok {
        Ok(())
    } else {
        Err(open_error(&PaneOpenError::folder(cwd)))
    }
}

fn env_name_ok(k: &str) -> bool {
    !k.is_empty()
        && k.len() <= 64
        && k.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

impl profiles::Host for PluginCtx {
    fn set_profiles(&mut self, list: Vec<profiles::Profile>) -> R<()> {
        self.set_profiles_with(list.into_iter().map(|p| (p, None)).collect())
    }
}

impl PluginCtx {
    /// `profiles.set-profiles`, and `profiles2.set-profiles` (API 1.6) with
    /// the ssh facts the caller checked: a profile with them carries the
    /// argv the host built, whose executable the caller checked too.
    pub(crate) fn set_profiles_with(
        &mut self,
        list: Vec<(
            profiles::Profile,
            Option<crabitty_plugin_api::index::CachedSsh>,
        )>,
    ) -> R<()> {
        self.need(Capability::Profiles)?;
        if list.len() > 1000 {
            return Err(Error::Invalid("at most 1000 profiles".into()));
        }
        let mut out = Vec::with_capacity(list.len());
        for (p, ssh) in list {
            if p.name.is_empty()
                || p.name.chars().count() > 64
                || p.name.contains('/')
                || p.name.chars().any(char::is_control)
            {
                return Err(Error::Invalid(format!("profile name {:?}", p.name)));
            }
            let argv0 = p
                .argv
                .first()
                .ok_or_else(|| Error::Invalid("profile argv is empty".into()))?;
            if ssh.is_none() {
                let exe = self.program_name(argv0)?;
                if let Check::Denied(n) = self.shared.grants.pane_open(Some(&exe)) {
                    return Err(Error::Denied(n));
                }
            }
            if p.argv.iter().any(|a| a.contains('\0')) || p.argv.len() > 256 {
                return Err(Error::Invalid("bad argv".into()));
            }
            if p.env.len() > 32
                || p.env
                    .iter()
                    .any(|kv| !env_name_ok(&kv.key) || kv.value.contains('\0'))
            {
                return Err(Error::Invalid("env: at most 32 names of [A-Z0-9_]".into()));
            }
            if self.shared.trust != TrustLevel::Bundled
                && let Some(kv) = p.env.iter().find(|kv| picks_the_program(&kv.key))
            {
                return Err(Error::Invalid(format!(
                    "env: {} would change which program starts",
                    kv.key
                )));
            }
            out.push(CachedProfile {
                name: p.name,
                argv: p.argv,
                cwd: p.cwd,
                env: p.env.into_iter().map(|kv| (kv.key, kv.value)).collect(),
                keywords: sanitize::line(&p.keywords, 256),
                theme: p.theme.map(|t| sanitize::line(&t, 128)),
                ssh,
            });
        }
        self.rate()?;
        self.used("profiles", "");
        for p in out.iter().filter(|p| p.ssh.is_none()) {
            if !is_program_name(&p.argv[0]) {
                self.used("pane.open", &logged_program(&p.argv[0]));
            }
        }
        let _ = self.shared.env.tx.send(HostMsg::Profiles {
            plugin: self.shared.id.clone(),
            generation: self.shared.generation,
            profiles: out,
        });
        Ok(())
    }
}

impl events::Host for PluginCtx {
    fn subscribe(&mut self, kinds: events::Kinds, panes: Option<Vec<u64>>) -> R<()> {
        use events::Kinds as K;
        if kinds.intersects(K::PANES | K::PANE_STATE | K::BELL) {
            self.need(Capability::TerminalInfo)?;
        }
        if kinds.contains(K::COMMANDS) {
            self.need(Capability::TerminalCommands)?;
        }
        if kinds.contains(K::OUTPUT) {
            self.need(Capability::ScrollbackRead)?;
        }
        if kinds.contains(K::RECORDING) {
            self.need(Capability::TerminalRecord)?;
        }
        if panes.as_ref().is_some_and(|p| p.len() > 1024) {
            return Err(Error::Invalid("at most 1024 panes".into()));
        }
        *lock(&self.shared.subscription) = crate::env::Subscription {
            kinds: crate::events::bit(kinds),
            panes,
        };
        if kinds == events::Kinds::empty() {
            lock(&self.shared.events).clear();
            lock(&self.shared.ext.capture).clear();
        }
        let _ = self.shared.env.tx.send(HostMsg::Subscribed {
            plugin: self.shared.id.clone(),
            generation: self.shared.generation,
        });
        Ok(())
    }
}

impl ui::Host for PluginCtx {
    fn notify(&mut self, title: String, body: String, urgency: ui::Urgency) -> R<()> {
        self.need(Capability::UiNotify)?;
        self.rate()?;
        self.used("ui.notify", "");
        self.request(PluginRequest::Notify {
            plugin: self.shared.id.clone(),
            title: sanitize::line(&title, 64),
            body: sanitize::text(&body, 256),
            urgency: match urgency {
                ui::Urgency::Low => 0,
                ui::Urgency::Normal => 1,
                ui::Urgency::Critical => 2,
            },
        });
        Ok(())
    }

    fn set_status(
        &mut self,
        item: String,
        window: Option<u64>,
        status: Option<ui::Status>,
    ) -> R<()> {
        self.no_ui()?;
        self.need(Capability::UiStatus)?;
        if !self.shared.manifest.status.iter().any(|s| s.id == item) {
            return Err(Error::Invalid(format!(
                "status item {item:?} is not declared"
            )));
        }
        let status = match status {
            None => None,
            Some(s) => {
                let action = match &s.action {
                    Some(a) => Some(self.action_ref(a)?),
                    None => None,
                };
                Some(crate::hostloop::StatusValue {
                    text: sanitize::line(&s.text, 48),
                    tooltip: s.tooltip.map(|t| sanitize::text(&t, 256)),
                    action,
                    tone: tone(s.tone),
                })
            }
        };
        self.rate()?;
        let _ = self.shared.env.tx.send(HostMsg::Status {
            plugin: self.shared.id.clone(),
            generation: self.shared.generation,
            item,
            window,
            status,
        });
        Ok(())
    }

    fn open_prompt(&mut self, window: Option<u64>, prompt: ui::Prompt) -> R<u64> {
        self.no_ui()?;
        self.need(Capability::UiPrompt)?;
        self.rate()?;
        let id = self.shared.env.next_id();
        let plugin = self.shared.id.clone();
        let w = window.map(WindowId);
        let req = match prompt {
            ui::Prompt::Confirm(c) => PluginRequest::Confirm {
                plugin: plugin.clone(),
                prompt: id,
                window: w,
                request: ConfirmRequest {
                    title: sanitize::line(&c.title, 128),
                    detail: sanitize::text(&c.detail, 1024),
                    accept: sanitize::line(&c.accept_label, 32),
                    destructive: c.destructive,
                },
            },
            ui::Prompt::Text(t) => PluginRequest::TextPrompt {
                plugin: plugin.clone(),
                prompt: id,
                window: w,
                label: sanitize::line(&t.label, 128),
                initial: sanitize::line(&t.initial, 1024),
                secret: t.secret,
            },
            ui::Prompt::Pick(items) => {
                if items.len() > 10_000 {
                    return Err(Error::Invalid("at most 10000 items".into()));
                }
                let mut out = Vec::with_capacity(items.len());
                for i in items {
                    if !sanitize::valid_id(&i.id, 256) {
                        return Err(Error::Invalid("item ids are 1 to 256 bytes".into()));
                    }
                    out.push((
                        i.id,
                        sanitize::line(&i.title, 128),
                        i.detail.map(|d| sanitize::line(&d, 128)),
                        sanitize::line(&i.keywords, 256),
                    ));
                }
                PluginRequest::Pick {
                    plugin: plugin.clone(),
                    prompt: id,
                    window: w,
                    items: out,
                }
            }
        };
        // One open prompt per plugin per window: the earlier one is
        // cancelled.
        let earlier: Vec<u64> = {
            let mut p = lock(&self.shared.prompts);
            let old: Vec<u64> = p
                .iter()
                .filter(|(_, (win, file))| *win == window && !*file)
                .map(|(k, _)| *k)
                .collect();
            for o in &old {
                p.remove(o);
            }
            p.insert(id, (window, false));
            old
        };
        for old in earlier {
            self.request(PluginRequest::ClosePrompt {
                plugin: plugin.clone(),
                prompt: old,
            });
            let _ = self.shared.env.tx.send(HostMsg::Cancelled {
                plugin: plugin.clone(),
                generation: self.shared.generation,
                prompt: old,
            });
        }
        self.used("ui.prompt", "");
        self.request(req);
        Ok(id)
    }

    fn close_prompt(&mut self, id: u64) -> R<()> {
        self.need(Capability::UiPrompt)?;
        if lock(&self.shared.prompts).remove(&id).is_none() {
            return Err(Error::Gone);
        }
        self.request(PluginRequest::ClosePrompt {
            plugin: self.shared.id.clone(),
            prompt: id,
        });
        let _ = self.shared.env.tx.send(HostMsg::Cancelled {
            plugin: self.shared.id.clone(),
            generation: self.shared.generation,
            prompt: id,
        });
        Ok(())
    }

    fn show_text_panel(
        &mut self,
        panel: String,
        window: Option<u64>,
        title: String,
        text: String,
        b: Vec<ui::Button>,
    ) -> R<()> {
        if text.len() > 1 << 20 {
            return Err(Error::Invalid("at most 1 MiB of text".into()));
        }
        self.show_panel(
            panel,
            window,
            title,
            PanelContent::Text(sanitize::text(&text, 1 << 20)),
            b,
        )
    }

    fn show_list_panel(
        &mut self,
        panel: String,
        window: Option<u64>,
        title: String,
        rows: Vec<ui::ListRow>,
        row_actions: Vec<ui::Button>,
        b: Vec<ui::Button>,
    ) -> R<()> {
        if rows.len() > 10_000 {
            return Err(Error::Invalid("at most 10000 rows".into()));
        }
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            if !sanitize::valid_id(&r.id, 256) {
                return Err(Error::Invalid("row ids are 1 to 256 bytes".into()));
            }
            out.push(PanelRow {
                id: r.id,
                title: sanitize::line(&r.title, 256),
                detail: r.detail.map(|d| sanitize::line(&d, 256)),
                group: r.group.map(|g| sanitize::line(&g, 128)),
                badges: r
                    .badges
                    .iter()
                    .take(4)
                    .map(|x| sanitize::line(x, 16))
                    .collect(),
                tone: tone(r.tone),
            });
        }
        let row_actions = buttons(row_actions, 16)?;
        self.show_panel(
            panel,
            window,
            title,
            PanelContent::List {
                rows: out,
                row_actions,
            },
            b,
        )
    }

    fn show_form_panel(
        &mut self,
        panel: String,
        window: Option<u64>,
        title: String,
        fields: Vec<ui::Field>,
        b: Vec<ui::Button>,
    ) -> R<()> {
        if fields.len() > 64 {
            return Err(Error::Invalid("at most 64 fields".into()));
        }
        let mut out = Vec::with_capacity(fields.len());
        for f in fields {
            if !sanitize::valid_id(&f.id, 64) {
                return Err(Error::Invalid("field ids are 1 to 64 bytes".into()));
            }
            let kind = match f.kind {
                ui::FieldKind::Text(secret) => FieldKind::Text(secret),
                ui::FieldKind::Multiline => FieldKind::Multiline,
                ui::FieldKind::Toggle => FieldKind::Toggle,
                ui::FieldKind::Integer((a, b)) => {
                    if a > b {
                        return Err(Error::Invalid("integer range min > max".into()));
                    }
                    FieldKind::Integer(a, b)
                }
                ui::FieldKind::Choice(c) => {
                    if c.len() > 256 {
                        return Err(Error::Invalid("at most 256 choices".into()));
                    }
                    FieldKind::Choice(
                        c.into_iter()
                            .map(|(v, l)| (sanitize::line(&v, 256), sanitize::line(&l, 128)))
                            .collect(),
                    )
                }
            };
            out.push(FormField {
                id: f.id,
                label: sanitize::line(&f.label, 128),
                help: f.help.map(|h| sanitize::text(&h, 1024)),
                kind,
                value: sanitize::text(&f.value, 64 << 10),
                error: f.error.map(|e| sanitize::line(&e, 256)),
            });
        }
        self.show_panel(panel, window, title, PanelContent::Form(out), b)
    }

    fn close_panel(&mut self, panel: String) -> R<()> {
        self.need(Capability::UiPanel)?;
        if !lock(&self.shared.panels).remove(&panel) {
            return Err(Error::Gone);
        }
        self.request(PluginRequest::ClosePanel {
            plugin: self.shared.id.clone(),
            panel,
        });
        Ok(())
    }

    fn choose_file(
        &mut self,
        mode: ui::FileDialogMode,
        title: String,
        suggested_name: Option<String>,
    ) -> R<u64> {
        self.no_ui()?;
        self.need(Capability::UiFileDialog)?;
        if let Some(n) = &suggested_name
            && (n.is_empty()
                || n.len() > 255
                || n.contains(['/', '\\', '\0'])
                || n == "."
                || n == "..")
        {
            return Err(Error::Invalid("suggested name is a file name".into()));
        }
        self.rate()?;
        let id = self.shared.env.next_id();
        lock(&self.shared.prompts).insert(id, (None, true));
        self.used("ui.file-dialog", "");
        self.request(PluginRequest::ChooseFile {
            plugin: self.shared.id.clone(),
            prompt: id,
            save: matches!(mode, ui::FileDialogMode::Save),
            title: sanitize::line(&title, 128),
            suggested: suggested_name,
        });
        Ok(id)
    }
}

impl PluginCtx {
    fn show_panel(
        &mut self,
        panel: String,
        window: Option<u64>,
        title: String,
        content: PanelContent,
        b: Vec<ui::Button>,
    ) -> R<()> {
        self.no_ui()?;
        self.need(Capability::UiPanel)?;
        if !self.shared.manifest.panels.iter().any(|p| p.id == panel) {
            return Err(Error::Invalid(format!("panel {panel:?} is not declared")));
        }
        let buttons = buttons(b, 8)?;
        self.rate()?;
        lock(&self.shared.panels).insert(panel.clone());
        self.used("ui.panel", &panel);
        self.request(PluginRequest::ShowPanel(PanelModel {
            plugin: self.shared.id.clone(),
            panel,
            title: sanitize::line(&title, 128),
            window: window.map(WindowId),
            content,
            buttons,
        }));
        Ok(())
    }
}

impl palette::Host for PluginCtx {
    fn set_entries(&mut self, entries: Vec<palette::Entry>) -> R<()> {
        self.no_ui()?;
        if entries.len() > 1000 {
            return Err(Error::Invalid("at most 1000 entries".into()));
        }
        let mut out = Vec::with_capacity(entries.len());
        for e in entries {
            if self.shared.manifest.action(&e.action).is_none() {
                return Err(Error::Invalid(format!(
                    "{:?} is not an action of this plugin",
                    e.action
                )));
            }
            if let Some(a) = &e.argument
                && (a.is_empty() || a.len() > 200 || a.chars().any(char::is_control))
            {
                return Err(Error::Invalid("arguments are 1 to 200 bytes".into()));
            }
            out.push(CachedEntry {
                action: e.action,
                argument: e.argument,
                title: sanitize::line(&e.title, 128),
                keywords: sanitize::line(&e.keywords, 256),
            });
        }
        self.rate()?;
        let _ = self.shared.env.tx.send(HostMsg::Palette {
            plugin: self.shared.id.clone(),
            generation: self.shared.generation,
            entries: out,
        });
        Ok(())
    }
}

impl storage::Host for PluginCtx {
    fn get(&mut self, key: String) -> R<Option<Vec<u8>>> {
        lock(&self.shared.storage).get(&key).map_err(storage_err)
    }
    fn set(&mut self, key: String, value: Vec<u8>) -> R<()> {
        lock(&self.shared.storage)
            .set(&key, &value)
            .map_err(storage_err)
    }
    fn delete(&mut self, key: String) -> R<()> {
        lock(&self.shared.storage).delete(&key).map_err(storage_err)
    }
    fn keys(&mut self, prefix: String) -> R<Vec<String>> {
        lock(&self.shared.storage)
            .keys(&prefix)
            .map_err(storage_err)
    }
    fn read_file(&mut self, path: String) -> R<Vec<u8>> {
        lock(&self.shared.storage)
            .read_file(&path)
            .map_err(storage_err)
    }
    fn write_file(&mut self, path: String, contents: Vec<u8>) -> R<()> {
        lock(&self.shared.storage)
            .write_file(&path, &contents)
            .map_err(storage_err)
    }
    fn append_file(&mut self, path: String, contents: Vec<u8>) -> R<()> {
        lock(&self.shared.storage)
            .append_file(&path, &contents)
            .map_err(storage_err)
    }
    fn remove(&mut self, path: String) -> R<()> {
        lock(&self.shared.storage)
            .remove(&path)
            .map_err(storage_err)
    }
    fn list_dir(&mut self, path: String) -> R<Vec<String>> {
        lock(&self.shared.storage)
            .list_dir(&path)
            .map_err(storage_err)
    }
}

impl PluginCtx {
    fn handle(&mut self, handle: u64) -> R<std::path::PathBuf> {
        self.need(Capability::UiFileDialog)?;
        let p = lock(&self.shared.files)
            .get(&handle)
            .cloned()
            .ok_or(Error::Gone)?;
        if self.shared.env.layout.is_protected(&p) {
            return Err(Error::Denied("the application's own directories".into()));
        }
        Ok(p)
    }
}

impl files::Host for PluginCtx {
    fn read(&mut self, handle: u64) -> R<Vec<u8>> {
        let p = self.handle(handle)?;
        let md = std::fs::metadata(&p).map_err(|e| Error::Other(e.to_string()))?;
        if md.len() > MAX_FILE {
            return Err(Error::Invalid("file over 64 MiB".into()));
        }
        self.used("ui.file-dialog", &p.to_string_lossy());
        std::fs::read(&p).map_err(|e| Error::Other(e.to_string()))
    }
    fn write(&mut self, handle: u64, contents: Vec<u8>) -> R<()> {
        let p = self.handle(handle)?;
        if contents.len() as u64 > MAX_FILE {
            return Err(Error::Invalid("at most 64 MiB".into()));
        }
        self.used("ui.file-dialog", &p.to_string_lossy());
        let dir = p
            .parent()
            .ok_or_else(|| Error::Invalid("no directory".into()))?;
        let tmp = dir.join(format!(".plugin-write-{}-{handle}", std::process::id()));
        let res = (|| -> std::io::Result<()> {
            use std::io::Write as _;
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&contents)?;
            f.sync_all()?;
            std::fs::rename(&tmp, &p)
        })();
        if res.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        res.map_err(|e| Error::Other(e.to_string()))
    }
}

impl secrets::Host for PluginCtx {
    fn get(&mut self, name: String) -> R<Option<String>> {
        self.secret_name(&name)?;
        self.shared
            .env
            .services
            .secrets
            .get(&self.shared.env.secret_service(&self.shared.id), &name)
            .map_err(secret_err)
    }
    fn set(&mut self, name: String, value: String) -> R<()> {
        self.secret_name(&name)?;
        if value.len() > 8 << 10 {
            return Err(Error::Invalid("values are at most 8 KiB".into()));
        }
        self.shared
            .env
            .services
            .secrets
            .set(
                &self.shared.env.secret_service(&self.shared.id),
                &name,
                &value,
            )
            .map_err(secret_err)
    }
    fn delete(&mut self, name: String) -> R<()> {
        self.secret_name(&name)?;
        self.shared
            .env
            .services
            .secrets
            .delete(&self.shared.env.secret_service(&self.shared.id), &name)
            .map_err(secret_err)
    }
}

/// A keychain failure for the plugin: a dismissed unlock prompt is
/// `cancelled`; no keychain is `unsupported` with the reason; anything
/// else is `other`.
fn secret_err(m: String) -> Error {
    if m.starts_with("the keychain stayed locked") {
        Error::Cancelled
    } else if m.starts_with("no keychain is available") || m.contains("not available") {
        Error::Unsupported(m)
    } else {
        Error::Other(m)
    }
}

impl PluginCtx {
    fn secret_name(&mut self, name: &str) -> R<()> {
        self.need(Capability::Secrets)?;
        if name.is_empty() || name.len() > 128 || name.chars().any(char::is_control) {
            return Err(Error::Invalid("names are 1 to 128 bytes".into()));
        }
        self.used("secrets", name);
        Ok(())
    }
}

impl net::Host for PluginCtx {
    fn fetch(&mut self, request: net::Request) -> R<net::Response> {
        let patterns = self.shared.grants.net_patterns();
        let call = lock(&self.shared.ext.net_call).clone();
        if patterns.is_empty() && call.grant.is_none() {
            return Err(Error::Denied("net".into()));
        }
        let url_text = request.url.clone();
        let req = crate::net::FetchRequest {
            method: request.method,
            url: request.url,
            headers: request
                .headers
                .into_iter()
                .map(|kv| (kv.key, kv.value))
                .collect(),
            body: request.body,
            timeout_ms: request.timeout_ms,
        };
        let start = Instant::now();
        let shared = self.shared.clone();
        let services = &shared.env.services;
        let mut on_use = |u: &crate::net::Url| {
            services
                .capability_log
                .record(&shared.id, "net", &u.origin());
        };
        let res = crate::net::fetch_for_call(
            &patterns,
            &call,
            req,
            services.net.as_ref(),
            services.resolver.as_ref(),
            &shared.net_in_flight,
            &mut on_use,
        );
        // Network time is not the plugin's computation time.
        self.extend(start.elapsed());
        match res {
            Ok(r) => Ok(net::Response {
                status: r.status,
                headers: r
                    .headers
                    .into_iter()
                    .map(|(key, value)| types::KeyValue { key, value })
                    .collect(),
                body: r.body,
            }),
            // Messages name the origin, never the path or query (a token
            // can be in either).
            Err(e) => {
                let s = |m: String| crate::net::scrub_url(&m, &url_text);
                Err(match e {
                    crate::net::NetError::Denied(m) => Error::Denied(s(m)),
                    crate::net::NetError::Invalid(m) => Error::Invalid(s(m)),
                    crate::net::NetError::Limited => Error::Limited,
                    crate::net::NetError::Unsupported(m) => Error::Unsupported(s(m)),
                    crate::net::NetError::Failed(m) => Error::Other(s(m)),
                })
            }
        }
    }
}

impl clipboard::Host for PluginCtx {
    fn write_text(&mut self, text: String) -> R<()> {
        self.no_ui()?;
        self.need(Capability::ClipboardWrite)?;
        if text.len() > MAX_CLIPBOARD {
            return Err(Error::Invalid("at most 1 MiB".into()));
        }
        self.rate()?;
        self.used("clipboard.write", "");
        self.request(PluginRequest::SetClipboard(text));
        Ok(())
    }
    fn read_text(&mut self) -> R<String> {
        self.no_ui()?;
        self.need(Capability::ClipboardRead)?;
        self.used("clipboard.read", "");
        self.shared
            .env
            .services
            .clipboard
            .read_text()
            .map_err(Error::Unsupported)
    }
}

impl timers::Host for PluginCtx {
    fn start(&mut self, delay_ms: u32, repeat: bool) -> R<u64> {
        if delay_ms < MIN_TIMER_MS {
            return Err(Error::Invalid(format!("at least {MIN_TIMER_MS} ms")));
        }
        let id = self.shared.env.next_id();
        {
            let mut t = lock(&self.shared.timers);
            if t.len() >= MAX_TIMERS {
                return Err(Error::Limited);
            }
            t.insert(id);
        }
        let _ = self.shared.env.tx.send(HostMsg::TimerStart {
            plugin: self.shared.id.clone(),
            generation: self.shared.generation,
            id,
            delay: Duration::from_millis(u64::from(delay_ms)),
            repeat,
        });
        Ok(id)
    }
    fn cancel(&mut self, id: u64) {
        lock(&self.shared.timers).remove(&id);
    }
}

impl settings::Host for PluginCtx {
    fn get_all(&mut self) -> R<Vec<types::KeyValue>> {
        let source = &self.shared.env.services.settings;
        if let Some(table) = source.table(&self.shared.id) {
            // The user's table checked against the declaration; a value
            // that does not fit falls back to the default (spec 9.3).
            let page = crate::activation::settings_page(&self.shared.manifest);
            let (values, problems) =
                crabitty_core::plugins::effective_settings(&page, Some(&table));
            for p in problems {
                self.shared.log.host(&format!("setting {p}"));
            }
            return Ok(values
                .into_iter()
                .map(|(key, v)| types::KeyValue {
                    key,
                    value: v.to_toml_text(),
                })
                .collect());
        }
        let user = source.values(&self.shared.id);
        Ok(self
            .shared
            .manifest
            .settings
            .iter()
            .map(|s| types::KeyValue {
                key: s.key.clone(),
                value: user
                    .iter()
                    .find(|(k, _)| *k == s.key)
                    .map_or_else(|| s.default.clone(), |(_, v)| v.clone()),
            })
            .collect())
    }
}

/// Builds the linker: every interface of the `plugin` world and the WASI
/// shim. Built once per engine.
pub fn build_linker(engine: &wasmtime::Engine) -> wasmtime::Result<Linker<PluginCtx>> {
    let mut linker = Linker::new(engine);
    crate::bindings::plugin::PluginExt8::add_to_linker::<
        PluginCtx,
        wasmtime::component::HasSelf<PluginCtx>,
    >(&mut linker, |c| c)?;
    crate::wasi::add_to_linker(&mut linker)?;
    Ok(linker)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Broken, a path would pass for a name (a third party's own file
    /// would run outside its box), or a plain name would be refused.
    #[test]
    fn a_program_name_is_no_path_on_any_system() {
        for ok in [
            "ssh",
            "wsl.exe",
            "codex.cmd",
            "CODEX.BAT",
            "g++",
            "python3.12",
            "a b",
        ] {
            assert!(is_program_name(ok), "{ok}");
        }
        for bad in [
            "",
            ".",
            "..",
            "./sh",
            "../sh",
            ".sh",
            "/bin/sh",
            "bin/sh",
            "sh/",
            "\\sh",
            "a\\sh",
            r"\\host\share\sh",
            "C:sh",
            r"C:\sh.exe",
            r".\codex.cmd",
            "./codex.cmd",
            r"bin\codex.cmd",
            "C:codex.cmd",
            ".cmd",
            "sh:x",
        ] {
            assert!(!is_program_name(bad), "{bad:?}");
        }
        let argv = |a: &str| vec![a.to_owned()];
        let env = |k: &str| vec![(k.to_owned(), "x".to_owned())];
        for trust in [
            TrustLevel::Trusted,
            TrustLevel::Signed,
            TrustLevel::Unsigned,
        ] {
            assert!(may_start(trust, &argv("sh"), &env("TERM")));
            assert!(!may_start(trust, &argv("/bin/sh"), &[]));
            assert!(!may_start(trust, &[], &[]));
            for k in ["PATH", "PATHEXT", "LD_PRELOAD", "DYLD_INSERT_LIBRARIES"] {
                assert!(!may_start(trust, &argv("sh"), &env(k)), "{trust:?} {k}");
            }
        }
        assert!(may_start(
            TrustLevel::Bundled,
            &argv("/bin/sh"),
            &env("PATH")
        ));
    }

    /// Only a bundled plugin's own declared capabilities stay dark; every
    /// other trust level lights the indicator for every use, declared or
    /// not.
    #[test]
    fn indicator_rule_for_each_trust_level() {
        let declared = [
            Capability::TerminalCommands,
            Capability::PtyWrite { any: false },
        ];
        for trust in [
            TrustLevel::Bundled,
            TrustLevel::Trusted,
            TrustLevel::Signed,
            TrustLevel::Unsigned,
        ] {
            let bundled = trust == TrustLevel::Bundled;
            assert_eq!(
                lights_indicator(trust, &declared, "terminal.commands"),
                !bundled,
                "{trust:?}"
            );
            assert_eq!(
                lights_indicator(trust, &declared, "pty.write"),
                !bundled,
                "{trust:?}: the scope does not matter"
            );
            assert!(
                lights_indicator(trust, &declared, "scrollback.read"),
                "{trust:?}: not declared, so it lights"
            );
            assert!(
                lights_indicator(trust, &[], "terminal.commands"),
                "{trust:?}"
            );
        }
    }
}
