//! One reading session ([`Reading`]): which logs a question reads, and the
//! questions themselves, driven to a deadline.
//!
//! - **This computer's windows** (`local`): the window's log, read from
//!   its folder without writing ([`crate::offline`]), offered only where
//!   the caller says the window's folder is this process's own
//!   ([`ReadingOptions::window_log`]).
//! - **Sessions** (`service`): the session daemon's log over its `audit`
//!   channel ([`Service`]); when this computer's daemon does not run it is
//!   read from its folder instead (the daemon is never started for a
//!   search). The daemon writes an access record for every channel; a log
//!   read from its folder gets none.
//! - **Marked computers** (`host:<alias>`): over ssh, never asking
//!   anything ([`crate::host`]); which ones is [`Remote`], resolved against
//!   the SSH Manager's list ([`crate::hosts`]) by the audit log's own rule
//!   ([`scope::resolve`]).
//!
//! The reading side keeps its key pins in a private folder
//! ([`crate::pins::Staged`]); [`Reading::finish`] creates in the window's
//! folder only pins it did not have.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_core::views as cv;
use crabitty_keychain::Keychain;
use crabitty_plugin_audit_log::directory::Directory;
use crabitty_plugin_audit_log::drive::{self, Driver};
use crabitty_plugin_audit_log::query::{self, At, Filter, OutEvent, PaneSummary, Row, Timeline};
use crabitty_plugin_audit_log::remote::{
    self, DetailsView, Got, PartState, QueryApi, Reach, SearchPage, SourceState,
};
pub use crabitty_plugin_audit_log::scope::Selector;
use crabitty_plugin_audit_log::scope::{self, Choice, LocalSource, Scope, SourceWord, Words};

use crate::host::{self, ClientHost, HostOptions, OpenPipe, Target};
use crate::offline::{self, Instance, KeyRead, OfflineLog};
use crate::pins::{self, Staged};

/// Rows a search gives at most.
pub const MAX_ROWS: usize = 2000;
/// Rows a search gives when the caller does not say.
pub const DEFAULT_ROWS: usize = 50;
/// Bytes of stored output fetched for one command at most.
pub const MAX_OUTPUT: usize = 2 << 20;
/// The longest single wait for channel events.
const STEP: Duration = Duration::from_millis(50);

/// The sentence of a host that did not answer before the question's
/// deadline.
pub fn no_answer(alias: &str) -> String {
    remote::reach_sentence(
        crabitty_plugin_rpc::hosts::ReachKind::Offline,
        alias,
        u64::from(remote::QUIET_TIMEOUT_MS),
    )
}

/// The panes of each source asked, or why it could not be read.
pub type PanesOf = Vec<(String, Result<Vec<PaneSummary>, String>)>;

/// Where "Sessions" is read.
pub enum Service {
    /// This computer's daemon (`None`: the user's own endpoint), read
    /// from its folder when it does not run.
    Local {
        /// The endpoint.
        endpoint: Option<PathBuf>,
    },
    /// The daemon of a host over ssh (`-H HOST`): its sessions are
    /// "Sessions on <host>".
    Host(String),
    /// A channel the caller opens itself (the text client's link), named
    /// for its machine.
    Custom {
        /// Opens the channel.
        open: OpenPipe,
        /// The machine, for the source's title.
        machine: Option<String>,
    },
    /// Not read.
    Nothing,
}

impl std::fmt::Debug for Service {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Local { endpoint } => {
                f.debug_struct("Local").field("endpoint", endpoint).finish()
            }
            Self::Host(h) => f.debug_tuple("Host").field(h).finish(),
            Self::Custom { machine, .. } => {
                f.debug_struct("Custom").field("machine", machine).finish()
            }
            Self::Nothing => f.write_str("Nothing"),
        }
    }
}

/// What a reading session reads and how.
pub struct ReadingOptions {
    /// The application's data folder (the one holding `plugins/`): the
    /// window's log, the daemon's log, the SSH Manager's list. `None`:
    /// none of them.
    pub data_root: Option<PathBuf>,
    /// The application's state folder (the daemon's keychain files).
    pub state_dir: Option<PathBuf>,
    /// Where "Sessions" is.
    pub service: Service,
    /// Read this computer's window log (only where this process runs on
    /// this computer as the window's account).
    pub window_log: bool,
    /// Stored output is asked for: the output keys are read.
    pub output: bool,
    /// The window's keychain (`None`: [`offline::window_keychain`]).
    pub window_keychain: Option<Box<dyn Keychain>>,
    /// The daemon's keychain (`None`: [`offline::daemon_keychain`]).
    pub daemon_keychain: Option<Box<dyn Keychain>>,
    /// `[session.host."<alias>"] remote_command` for an alias.
    pub remote_command: host::RemoteCommand,
    /// How long one computer may take ([`host::DEADLINE`]).
    pub deadline: Duration,
    /// Computers contacted at once at most ([`host::MAX_DIALS`]).
    pub max_dials: usize,
}

impl Default for ReadingOptions {
    fn default() -> Self {
        Self {
            data_root: None,
            state_dir: None,
            service: Service::Nothing,
            window_log: false,
            output: false,
            window_keychain: None,
            daemon_keychain: None,
            remote_command: Arc::new(|_| None),
            deadline: host::DEADLINE,
            max_dials: host::MAX_DIALS,
        }
    }
}

impl std::fmt::Debug for ReadingOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadingOptions")
            .field("data_root", &self.data_root)
            .field("service", &self.service)
            .field("window_log", &self.window_log)
            .field("output", &self.output)
            .finish_non_exhaustive()
    }
}

/// Which marked computers a question reads.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Remote {
    /// None.
    #[default]
    No,
    /// Every marked computer.
    All,
    /// The marked computers of this group.
    Group(String),
    /// The marked computers with this tag.
    Tag(String),
    /// These computers (aliases; marked or not).
    Hosts(Vec<String>),
}

/// Which logs a question reads.
///
/// A selector (`on:group:`, `on:tag:`, `on:env:`, as the History tab's
/// query takes them) narrows this computer's logs to the commands that ran
/// on the hosts it names (their aliases, `HostName`s, the machine names
/// they gave, the alias a connection was made to) and, with `contact`,
/// also reads the marked computers it names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choose {
    /// This computer's windows.
    pub here: bool,
    /// The sessions.
    pub sessions: bool,
    /// Marked computers chosen without a selector (`All`, `Hosts`), or the
    /// tab's remembered choice (`Group`, `Tag`; read only when there is no
    /// selector).
    pub remote: Remote,
    /// Selectors.
    pub selectors: Vec<Selector>,
    /// Read the marked computers the selectors name (else this computer's
    /// logs only, narrowed, and nobody is contacted).
    pub contact: bool,
    /// Computers left out (`skip:`).
    pub skip: Vec<String>,
}

impl Default for Choose {
    fn default() -> Self {
        Self {
            here: true,
            sessions: true,
            remote: Remote::No,
            selectors: Vec::new(),
            contact: true,
            skip: Vec::new(),
        }
    }
}

/// A search's rows and how its sources stood.
#[derive(Clone, Debug, Default)]
pub struct Found {
    /// Newest first: (source, row), at most the limit asked.
    pub rows: Vec<(String, Row)>,
    /// More rows than the limit matched.
    pub truncated: bool,
    /// Each source of this computer: its state (`None`: read).
    pub local: Vec<(String, Option<String>)>,
    /// Each marked computer, in the scope's order.
    pub reach: Vec<(String, Reach)>,
    /// How the marked computers answered, when any were asked.
    pub summary: Option<String>,
    /// Sentences about the search (the scope's, the pages', the
    /// keyring's).
    pub notes: Vec<String>,
    /// Some source could be read.
    pub read_any: bool,
}

/// Stored output of one command, read.
#[derive(Clone, Debug, Default)]
pub struct OutputRead {
    /// The output (head, cut, tail) for the replay.
    pub output: Option<cv::Output>,
    /// The stored bytes as fetched (only for a caller that writes them as
    /// base64 inside JSON, never to a terminal).
    pub raw: Vec<u8>,
    /// Why there is none, or what was left out.
    pub note: Option<String>,
}

/// One reading session (see the module).
pub struct Reading {
    api: QueryApi,
    host: ClientHost,
    pins: Option<Staged>,
    window: Option<OfflineLog>,
    directory: Directory,
    notes: Vec<String>,
    service_title: String,
    service_offline: bool,
}

impl std::fmt::Debug for Reading {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reading")
            .field("host", &self.host)
            .field("window", &self.window.is_some())
            .finish_non_exhaustive()
    }
}

fn key_for(
    instance: Instance,
    kc: Option<Box<dyn Keychain>>,
    state: Option<&std::path::Path>,
    notes: &mut Vec<String>,
) -> Option<crabitty_plugin_audit_log::okey::OutputKey> {
    let kc = kc.unwrap_or_else(|| match instance {
        Instance::Window => offline::window_keychain(),
        Instance::Daemon => offline::daemon_keychain(state.unwrap_or(std::path::Path::new("."))),
    });
    match offline::read_output_key(kc.as_ref(), &instance.service()) {
        KeyRead::Key(k) => Some(k),
        KeyRead::NoKey => None,
        KeyRead::Unreadable(_) => {
            if !notes.iter().any(|n| n == offline::NOTE_KEYRING) {
                notes.push(offline::NOTE_KEYRING.to_owned());
            }
            None
        }
    }
}

impl Reading {
    /// Opens a reading session: the window's log (when asked and present),
    /// the daemon's log read from disk for when the daemon does not run,
    /// the SSH Manager's list, the key pins; nothing is contacted yet. The
    /// output keys are read only with [`ReadingOptions::output`].
    ///
    /// # Errors
    /// A private folder or a reader thread could not be made.
    pub fn open(o: ReadingOptions) -> std::io::Result<Self> {
        let mut notes = Vec::new();
        let window_dir = o.data_root.as_deref().map(|r| Instance::Window.folder(r));
        let window = match (&window_dir, o.window_log) {
            (Some(d), true) if offline::has_log(d) => {
                let key = if o.output {
                    key_for(Instance::Window, o.window_keychain, None, &mut notes)
                } else {
                    None
                };
                OfflineLog::open(d, key.as_ref())?
            }
            _ => None,
        };
        let pins = Staged::new(window_dir.as_deref())?;
        let mut api = QueryApi::new(pins.data());
        // Not typed: hosts are contacted at once.
        api.set_rest_ms(0);
        if let Some(w) = &window {
            api.set_reader(Arc::clone(&w.reader));
            api.set_local_key(w.key_hex.as_deref());
        }
        let directory = o
            .data_root
            .as_deref()
            .map(crate::hosts::read)
            .unwrap_or_default();
        api.set_directory(directory.clone());
        let (target, service_title) = match o.service {
            Service::Local { endpoint } => {
                let offline = match o.data_root.as_deref() {
                    Some(r) => {
                        let d = Instance::Daemon.folder(r);
                        if offline::has_log(&d) {
                            let key = if o.output {
                                key_for(
                                    Instance::Daemon,
                                    o.daemon_keychain,
                                    o.state_dir.as_deref(),
                                    &mut notes,
                                )
                            } else {
                                None
                            };
                            OfflineLog::open(&d, key.as_ref())?.map(|l| {
                                Box::new(host::Offline::new(Arc::clone(&l.reader), l.serve_info()))
                            })
                        } else {
                            None
                        }
                    }
                    None => None,
                };
                (
                    Target::Local { endpoint, offline },
                    crate::print::source_title(remote::SERVICE, None),
                )
            }
            Service::Host(alias) => {
                let t = crate::print::source_title(remote::SERVICE, Some(alias.as_str()));
                (Target::Host(alias), t)
            }
            Service::Custom { open, machine } => (
                Target::Custom(open),
                crate::print::source_title(remote::SERVICE, machine.as_deref()),
            ),
            Service::Nothing => (
                Target::Nothing,
                crate::print::source_title(remote::SERVICE, None),
            ),
        };
        let host = ClientHost::new(HostOptions {
            service: target,
            remote_command: o.remote_command,
            max_dials: o.max_dials,
            deadline: o.deadline,
            hello: host::reader_hello(),
        });
        Ok(Self {
            api,
            host,
            pins: Some(pins),
            window,
            directory,
            notes,
            service_title,
            service_offline: false,
        })
    }

    /// The SSH Manager's list as read.
    pub fn directory(&self) -> &Directory {
        &self.directory
    }

    /// Whether this computer's window log is read.
    pub fn has_window_log(&self) -> bool {
        self.window.is_some()
    }

    /// Sentences about the session so far (the keyring's).
    pub fn notes(&self) -> &[String] {
        &self.notes
    }

    /// A source's title as people read it.
    pub fn title(&self, source: &str) -> String {
        if source == remote::SERVICE {
            self.service_title.clone()
        } else {
            crate::print::source_title(source, None)
        }
    }

    /// Whether the session daemon's log was read from its folder (the
    /// daemon did not run).
    pub fn service_read_offline(&self) -> bool {
        self.service_offline || self.host.service_offline()
    }

    /// The host of this session's channels (which computers it dialled).
    pub fn host(&self) -> &ClientHost {
        &self.host
    }

    /// The reading side and its host, for a caller that drives the
    /// audit log's history view itself (the text client).
    pub fn parts(&mut self) -> (&mut QueryApi, &mut ClientHost) {
        (&mut self.api, &mut self.host)
    }

    /// Waits at most `wait` for channel events and hands them to the
    /// reading side; whether something arrived (ask again).
    pub fn pump(&mut self, wait: Duration) -> bool {
        let mut any = self.api.take_local();
        let ev = self.host.poll(wait);
        for e in &ev {
            any |= self.api.on_channel(&mut self.host, e);
        }
        any |= self.api.pump(&mut self.host);
        any |= self.api.take_local();
        self.service_offline |= self.host.service_offline();
        any
    }

    /// Asks `f` until it answers or `deadline` passes (`None`).
    fn wait_for<T>(
        &mut self,
        deadline: Instant,
        mut f: impl FnMut(&mut QueryApi, &mut ClientHost) -> Got<T>,
    ) -> Option<T> {
        loop {
            self.api.take_local();
            if let Got::Ready(v) = f(&mut self.api, &mut self.host) {
                return Some(v);
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            self.pump((deadline - now).min(STEP));
        }
    }

    /// Makes a host source known to the reading side (a handle of a host
    /// names it).
    fn ensure(&mut self, source: &str) {
        if let Some(a) = source.strip_prefix("host:") {
            let _ = self.api.add_host(&mut self.host, a);
        }
    }

    /// The scope of `c`, resolved as the History tab resolves its words
    /// ([`scope::resolve`]): this computer's logs as asked (the window's
    /// only when read), narrowed by the selectors, and the marked
    /// computers chosen.
    pub fn scope(&mut self, c: &Choose) -> Scope {
        let learned = self.api.learned_names();
        let mut sources = Vec::new();
        match &c.remote {
            Remote::All => sources.push(SourceWord::Remote),
            Remote::Hosts(h) => sources.extend(h.iter().map(|a| SourceWord::Host(a.clone()))),
            _ => {}
        }
        let r = if sources.is_empty() && c.selectors.is_empty() {
            let choice = match &c.remote {
                Remote::Group(g) => Choice::Group(g.clone()),
                Remote::Tag(t) => Choice::Tag(t.clone()),
                _ => Choice::Nothing,
            };
            scope::resolve(
                &Words {
                    skip: c.skip.clone(),
                    ..Words::default()
                },
                scope::Switches {
                    local: c.here || c.sessions,
                    remote: choice != Choice::Nothing,
                },
                &choice,
                &self.directory,
                &learned,
                &BTreeSet::new(),
            )
        } else {
            // Source words decide alone: this computer's logs as asked,
            // and the marked computers of the selectors when contacted.
            if c.here {
                sources.push(SourceWord::Here);
            }
            if c.sessions {
                sources.push(SourceWord::Service);
            }
            if c.contact && !c.selectors.is_empty() && !sources.contains(&SourceWord::Remote) {
                sources.push(SourceWord::Remote);
            }
            scope::resolve(
                &Words {
                    sources,
                    selectors: c.selectors.clone(),
                    skip: c.skip.clone(),
                },
                scope::Switches::default(),
                &Choice::Nothing,
                &self.directory,
                &learned,
                &BTreeSet::new(),
            )
        };
        let has_window = self.window.is_some();
        let mut out = r;
        out.local.retain(|l| match l {
            LocalSource::Here => c.here && has_window,
            LocalSource::Service => c.sessions,
        });
        out
    }

    /// A search over `scope`: at most `limit` rows (at most [`MAX_ROWS`]),
    /// newest first, until every source answered or `deadline` passed.
    pub fn search(
        &mut self,
        scope: &Scope,
        filter: &Filter,
        limit: usize,
        deadline: Instant,
    ) -> Found {
        let limit = limit.clamp(1, MAX_ROWS);
        let mut found = Found {
            notes: scope.notes.clone(),
            ..Found::default()
        };
        let mut cursor: Option<String> = None;
        let mut last: SearchPage;
        let mut failed_local: BTreeMap<String, String> = BTreeMap::new();
        loop {
            let want = (limit - found.rows.len()).min(query::MAX_LIMIT);
            last = drive::search_page_until(
                &mut self.api,
                &mut self.host,
                scope,
                filter,
                cursor.as_deref(),
                want,
                deadline,
            );
            self.service_offline |= self.host.service_offline();
            found.rows.extend(last.rows.iter().cloned());
            for (s, st) in &last.parts {
                if let PartState::Failed(why) = st
                    && !s.starts_with("host:")
                {
                    failed_local.insert(s.clone(), why.clone());
                }
            }
            if let Some(n) = &last.note
                && !found.notes.contains(n)
            {
                found.notes.push(n.clone());
            }
            if found.rows.len() >= limit || last.next.is_none() || last.pending {
                break;
            }
            cursor.clone_from(&last.next);
        }
        found.truncated = found.rows.len() >= limit && last.next.is_some();
        found.rows.truncate(limit);
        found.reach = last
            .reach
            .iter()
            .map(|(a, r)| {
                let r = match r {
                    // Still on its way when the time ran out.
                    Reach::Waiting | Reach::Connecting if last.pending => {
                        Reach::Failed(crabitty_plugin_rpc::hosts::ReachKind::Offline, no_answer(a))
                    }
                    r => r.clone(),
                };
                (a.clone(), r)
            })
            .collect();
        found.summary.clone_from(&last.summary);
        let infos = self.api.sources();
        for l in &scope.local {
            let id = l.id();
            let state = if let Some(why) = failed_local.get(id) {
                Some(why.clone())
            } else if id == remote::SERVICE {
                match infos.iter().find(|s| s.id == id).map(|s| &s.state) {
                    Some(SourceState::NotRunning) => Some(host::NOT_RUNNING.to_owned()),
                    Some(SourceState::Failed(s)) => Some(s.clone()),
                    _ => None,
                }
            } else {
                None
            };
            found.read_any |= state.is_none();
            found.local.push((id.to_owned(), state));
        }
        found.read_any |= found
            .reach
            .iter()
            .any(|(_, r)| matches!(r, Reach::Ready(_) | Reach::KeyChanged(..)));
        for n in &self.notes {
            if !found.notes.contains(n) {
                found.notes.push(n.clone());
            }
        }
        found
    }

    /// One record's details, its proof checked against its source's key.
    ///
    /// # Errors
    /// Why it cannot be shown (a sentence).
    pub fn details(
        &mut self,
        source: &str,
        row: &str,
        deadline: Instant,
    ) -> Result<DetailsView, String> {
        self.ensure(source);
        let (s, r) = (source.to_owned(), row.to_owned());
        self.wait_for(deadline, |api, h| api.details(h, &s, &r))
            .unwrap_or_else(|| Err(self.late(source)))
    }

    fn late(&self, source: &str) -> String {
        match source.strip_prefix("host:") {
            Some(a) => no_answer(a),
            None => format!("{} did not answer in time.", self.title(source)),
        }
    }

    /// A command's stored output (at most [`MAX_OUTPUT`] bytes fetched).
    pub fn output(&mut self, source: &str, row: &str, deadline: Instant) -> OutputRead {
        self.ensure(source);
        let max = if source == remote::LOCAL {
            1 << 20
        } else {
            crabitty_plugin_audit_log::proto::MAX_OUTPUT
        };
        let mut events: Vec<OutEvent> = Vec::new();
        let mut raw = Vec::new();
        let mut from = 0u64;
        let mut note = None;
        loop {
            let (s, r) = (source.to_owned(), row.to_owned());
            let got = self.wait_for(deadline, |api, h| api.output(h, &s, &r, from, max));
            let page = match got {
                Some(Ok(p)) => p,
                Some(Err(e)) => {
                    note = Some(e);
                    break;
                }
                None => {
                    note = Some(self.late(source));
                    break;
                }
            };
            for e in &page.events {
                if let OutEvent::Data { bytes, .. } = e {
                    raw.extend_from_slice(bytes);
                }
            }
            events.extend(page.events);
            match page.next {
                Some(n) if raw.len() < MAX_OUTPUT && n > from => from = n,
                Some(_) => {
                    note = Some("Only the first part of this output was read.".to_owned());
                    break;
                }
                None => break,
            }
        }
        let output = if events.is_empty() {
            None
        } else {
            match crate::convert::body(crabitty_plugin_audit_log::history::body_of(&events)) {
                cv::Body::Output(o) => Some(o),
                cv::Body::Missing(m) => {
                    note.get_or_insert(m);
                    None
                }
                cv::Body::Lines(_) => None,
            }
        };
        OutputRead { output, raw, note }
    }

    /// The commands of the pane that ran `row`, around it: `before`
    /// earlier and `after` later.
    ///
    /// # Errors
    /// Why they cannot be shown (a sentence).
    pub fn pane(
        &mut self,
        source: &str,
        row: &str,
        before: usize,
        after: usize,
        deadline: Instant,
    ) -> Result<Timeline, String> {
        let d = self.details(source, row, deadline)?;
        let (s, run, pane, at) = (
            source.to_owned(),
            d.row.run.clone(),
            d.row.pane,
            At::Row(row.to_owned()),
        );
        self.wait_for(deadline, |api, h| {
            api.timeline(h, &s, &run, pane, &at, before, after)
        })
        .unwrap_or_else(|| Err(self.late(source)))
    }

    /// The panes with history of each source, between `from` and `to`.
    pub fn panes(
        &mut self,
        sources: &[String],
        from: Option<u64>,
        to: Option<u64>,
        deadline: Instant,
    ) -> PanesOf {
        for s in sources {
            self.ensure(s);
        }
        let mut out = Vec::new();
        for s in sources {
            let id = s.clone();
            let r = self
                .wait_for(deadline, |api, h| api.panes(h, &id, from, to))
                .unwrap_or_else(|| Err(self.late(s)));
            out.push((s.clone(), r));
        }
        out
    }

    /// Whether each of `aliases` answers (one row asked of each).
    pub fn check(&mut self, aliases: &[String], deadline: Instant) -> Vec<(String, Reach)> {
        let scope = Scope {
            remote: aliases.to_vec(),
            ..Scope::default()
        };
        self.search(&scope, &Filter::default(), 1, deadline).reach
    }

    /// Ends the session: the pins of hosts met for the first time are
    /// created in the window's folder (never one it has); their names.
    pub fn finish(mut self) -> Vec<String> {
        self.api.close(&mut self.host);
        self.pins.take().map(|p| p.commit()).unwrap_or_default()
    }

    /// The sentence of a computer whose audit key changed
    /// ([`pins::key_changed`]).
    pub fn key_changed(alias: &str) -> String {
        pins::key_changed(alias)
    }
}
