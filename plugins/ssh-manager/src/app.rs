//! The plugin's behaviour (plugins spec 12.1), independent of the
//! transport: what each action, panel event and prompt answer does. The
//! service loop ([`crate::service`]) feeds it host calls; tests feed it a
//! [`crate::fake::FakeHost`].
//!
//! Rules kept everywhere here:
//! - connections are panes running the user's own `ssh -- <alias>`; the
//!   plugin never proxies a session or sees its bytes;
//! - every change to an `ssh_config` file is shown as a diff and written
//!   only after the user applies it, only if the file is unchanged since
//!   it was read, after a one-time backup into the plugin's storage, and
//!   followed by `ssh -G` before/after;
//! - host keys are never accepted or weakened: no `StrictHostKeyChecking`
//!   other than ssh's default is ever passed, and a changed key is removed
//!   only with `ssh-keygen -R` after an explicit, destructive confirmation;
//! - private keys are never read; passphrases never pass through the
//!   plugin;
//! - command marks go only to hosts the person switched them on for (the
//!   host or its group), and only when `ssh -G` says the host's settings
//!   allow a command at login; anything else connects plainly;
//! - the marks (history search, command marks) are kept in `hosts.meta`
//!   and saved at once, never through the review of `ssh_config` changes;
//!   the published host list ([`crate::publish`]) is written after every
//!   reload and every save of `hosts.meta`.

use std::collections::{BTreeMap, BTreeSet};

use crabitty_plugin_rpc::api::{Command, KeyValue};
use crabitty_plugin_rpc::hosts::{Profile2, SshLaunch, SshMarks, SshOpen};

use crate::classify::{self, Diagnosis};
use crate::config::{Document, Kind};
use crate::effective::{self, Effective};
use crate::host::{Grants, HostApi, HostError, Store};
use crate::hosts::{self, HostEntry};
use crate::include::{self, Graph, Problem};
use crate::keys::{self, AskpassSeam, KeySpec, KeyType, Version};
use crate::meta::{self, GroupMark, GroupMarks, HostMeta, MarkMode, Meta};
use crate::platform::Environment;
use crate::sessions::{self, Target};
use crate::ui::{
    self, Button, Field, FieldKind, FormEvent, ListRow, OpenRequest, PickItem, Placement, Prompt,
    Tone, UiEvent, limits,
};

/// Panel ids (declared in `plugin.toml`).
pub mod panels {
    /// The host list.
    pub const HOSTS: &str = "hosts";
    /// Add and edit form.
    pub const EDIT: &str = "edit";
    /// Review of a change.
    pub const DIFF: &str = "diff";
    /// Key generation form.
    pub const KEY: &str = "key";
    /// Reports (check results, agent keys, effective settings).
    pub const REPORT: &str = "report";
}

/// The plugin's settings (manifest `[[settings]]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// Where added hosts go.
    pub managed_file: String,
    /// Write `IdentitiesOnly yes` for managed hosts with an identity.
    pub identities_only: bool,
    /// WSL environments (`distro:user` list).
    pub wsl: Vec<Environment>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            managed_file: default_managed_file(),
            identities_only: true,
            wsl: Vec::new(),
        }
    }
}

/// `~/.ssh/config.d/<dir>.conf` (plugins spec 12.1).
pub fn default_managed_file() -> String {
    format!("~/.ssh/config.d/{}.conf", crabitty_brand::DIR_NAME)
}

/// Fixed facts of this run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paths {
    /// Main configuration (`~/.ssh/config`).
    pub main: String,
    /// Relative include base (`~/.ssh`).
    pub base: String,
    /// `known_hosts` used for fingerprints when ssh names none.
    pub known_hosts: String,
    /// `-F <file>` passed to every ssh the plugin runs (absolute; tests,
    /// and set-ups whose configuration is elsewhere). `None`: ssh reads
    /// its default files.
    pub ssh_config: Option<String>,
}

impl Default for Paths {
    fn default() -> Self {
        Self {
            main: "~/.ssh/config".into(),
            base: "~/.ssh".into(),
            known_hosts: "~/.ssh/known_hosts".into(),
            ssh_config: None,
        }
    }
}

/// A question the plugin asked and is waiting for.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Intent {
    ConnectPick(Placement, Option<u64>),
    /// "Attach sessions" without a host: which host.
    AttachHostPick(Option<u64>),
    /// "Attach sessions" on a host: which session (alias, window).
    AttachPick(String, Option<u64>),
    Delete(String),
    Forget {
        host: String,
        file: String,
    },
    Filter,
    Effective(String),
    /// A connection that would send command marks needs `ssh -G`, which
    /// runs the configuration's `Match exec` lines: (row, placement,
    /// window). Declined: connected without marks.
    ConnectMarks(String, Placement, Option<u64>),
    /// Which group a palette action is for.
    GroupPick(GroupMark, Option<u64>),
    /// Switching a group's mark off.
    GroupOff(GroupMark, String),
}

/// The row badge of a host in the history search ("in history search"
/// does not fit the panel's 16 characters).
pub const BADGE_SEARCH: &str = "history search";
/// The row badge of a host command marks are sent to.
pub const BADGE_MARKS: &str = "command marks";
/// Most hosts whose `ssh -G` runs for the contributed profiles at one
/// reload (marked hosts only; the rest of them get plain profiles).
pub const MAX_PROFILE_PROBES: usize = 32;

/// The help text of the history search toggle.
pub const SEARCH_HELP: &str = "When the history search includes remote systems, this computer is contacted without a password prompt and your search words are sent to it.";
/// The help text of the command marks choice.
pub const MARKS_HELP: &str = "When on, a connection opened here asks bash, zsh or fish on the host to mark the start and end of each command, for this login only. Nothing is written on the host, and its startup files run as usual. Every command then gets its own entry in the audit log. At login the host sees one long command line, which its monitoring may record. On zsh, commands typed with a leading space are left out of the host's history for that login.";

/// Whether a group carries `which`.
fn has(g: GroupMarks, which: GroupMark) -> bool {
    match which {
        GroupMark::Search => g.search,
        GroupMark::Marks => g.marks,
    }
}

/// `s` cut to at most `max` bytes on a character boundary.
fn cut_bytes(s: &str, max: usize) -> String {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

/// A validated form: alias, options to write (empty values remove), and
/// metadata.
pub type Planned = (String, Vec<(String, Vec<String>)>, HostMeta);
/// Validation messages per form field.
pub type FieldErrors = BTreeMap<&'static str, String>;

/// One file of a pending change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileChange {
    /// Path (as the plugin asks the broker for it).
    pub path: String,
    /// The bytes it was planned against.
    pub old: Vec<u8>,
    /// Whether it existed.
    pub existed: bool,
    /// The bytes to write.
    pub new: Vec<u8>,
    /// Not the managed file: the user's own.
    pub hand_edited: bool,
}

/// A change waiting for the user's review.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    /// Files in write order.
    pub files: Vec<FileChange>,
    /// Aliases whose effective settings to compare.
    pub aliases: Vec<String>,
    /// Metadata to store with it: (alias, its metadata, old alias).
    pub meta: Option<(String, HostMeta, Option<String>)>,
    /// One line describing it.
    pub summary: String,
}

/// One configuration source: an environment and what was read from it.
#[derive(Clone, Debug, Default)]
pub struct Source {
    /// Which environment.
    pub env: Option<Environment>,
    /// Its graph.
    pub graph: Graph,
    /// Its hosts.
    pub hosts: Vec<HostEntry>,
}

/// The plugin.
pub struct App<S: Store> {
    /// Granted capabilities.
    pub grants: Grants,
    /// Settings.
    pub settings: Settings,
    /// Paths.
    pub paths: Paths,
    /// Askpass availability (seam).
    pub askpass: AskpassSeam,
    /// Storage.
    pub store: S,
    /// Metadata.
    pub meta: Meta,
    /// The native source first, then WSL ones.
    pub sources: Vec<Source>,
    /// The list filter.
    pub filter: String,
    /// The change under review.
    pub pending: Option<Change>,
    /// The last applied change (for undo).
    pub applied: Option<Change>,
    /// Last diagnosis per alias.
    pub diagnoses: BTreeMap<String, Diagnosis>,
    /// `ssh -V`, once known.
    pub version: Option<Version>,
    /// What the plugin told the user, newest last (also the plugin log).
    pub messages: Vec<String>,
    /// The text of the last report panel (tests read it; the host shows it).
    pub last_report: String,
    /// The changed host key offered for removal: (alias, host as ssh names
    /// it, known_hosts file).
    pub forget_target: Option<(String, String, String)>,
    /// Agent sockets found by path (ADR 0104), probed with brokered
    /// `fs.stat` when the form opens.
    pub agents_found: Vec<String>,
    prompts: BTreeMap<u64, Intent>,
    editing: Option<(String, usize)>,
    /// What `ssh -G` said per alias since the last reload (`None`: it
    /// could not be run or failed); only marked hosts are asked.
    effective_cache: BTreeMap<String, Option<Effective>>,
    /// Hosts set to On whose failed command marks were told once.
    told_marks_failed: BTreeSet<String>,
}

impl<S: Store> std::fmt::Debug for App<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("App")
            .field("settings", &self.settings)
            .field("paths", &self.paths)
            .finish_non_exhaustive()
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn ok_or_log(messages: &mut Vec<String>, what: &str, r: Result<(), HostError>) {
    if let Err(e) = r {
        let m = format!("{what}: {e}");
        eprintln!("ssh-manager: {m}");
        messages.push(m);
    }
}

/// A settings value as the host sends it (TOML text of the declared
/// type): strings are unquoted.
fn toml_string(v: &str) -> Option<String> {
    let v = v.trim();
    let inner = v.strip_prefix('"')?.strip_suffix('"')?;
    (!inner.contains(['"', '\\']) && !inner.chars().any(char::is_control)).then(|| inner.to_owned())
}

impl<S: Store> App<S> {
    /// A plugin with these grants and storage.
    pub fn new(granted: &[String], store: S) -> Self {
        let meta = store
            .load(meta::FILE)
            .map(|b| Meta::parse(&b))
            .unwrap_or_default();
        Self {
            grants: Grants::parse(granted),
            settings: Settings::default(),
            paths: Paths::default(),
            askpass: AskpassSeam::Unavailable,
            store,
            meta,
            sources: Vec::new(),
            filter: String::new(),
            pending: None,
            applied: None,
            diagnoses: BTreeMap::new(),
            version: None,
            messages: Vec::new(),
            last_report: String::new(),
            forget_target: None,
            agents_found: Vec::new(),
            prompts: BTreeMap::new(),
            editing: None,
            effective_cache: BTreeMap::new(),
            told_marks_failed: BTreeSet::new(),
        }
    }

    fn say(&mut self, m: impl Into<String>) {
        let m = m.into();
        eprintln!("ssh-manager: {m}");
        self.messages.push(m);
        if self.messages.len() > 200 {
            self.messages.remove(0);
        }
    }

    /// Reads the settings from the host (`settings.get-all`); keeps the
    /// defaults when the host does not serve them yet.
    pub fn load_settings(&mut self, h: &mut dyn HostApi) {
        let Ok(kvs) = ui::settings(h) else {
            return;
        };
        for KeyValue { key, value } in kvs {
            match key.as_str() {
                "managed_file" => {
                    if let Some(p) = toml_string(&value) {
                        if p.starts_with("~/.ssh/") && self.grants.may_write(&p) == Some(true) {
                            self.settings.managed_file = p;
                        } else {
                            self.say(format!(
                                "The SSH manager may not write {p}, so hosts you add go to {}.",
                                ui::show_path(&self.settings.managed_file)
                            ));
                        }
                    }
                }
                "identities_only" => self.settings.identities_only = value.trim() == "true",
                "ssh_config_file" => {
                    if let Some(p) = toml_string(&value).filter(|p| !p.is_empty()) {
                        let absolute = p.starts_with('/') || p.get(1..2) == Some(":");
                        if absolute && self.grants.may_read(&p) != Some(false) {
                            self.paths.main = p.clone();
                            self.paths.ssh_config = Some(p);
                        } else {
                            self.say(format!(
                                "The configuration file setting {p} is ignored: it must be a full path the SSH manager may read."
                            ));
                        }
                    }
                }
                "wsl_distributions" => {
                    if let Some(s) = toml_string(&value) {
                        self.settings.wsl = crate::platform::parse_wsl_setting(&s);
                    }
                }
                _ => {}
            }
        }
    }

    /// `guest.activate`.
    pub fn activate(&mut self, h: &mut dyn HostApi) -> Result<(), String> {
        // Whether brokered programs can prompt (passphrases for new keys).
        self.askpass = match h.call("process.has-askpass", Vec::new()) {
            Ok(b) if <bool as crabitty_plugin_rpc::value::Value>::from_bytes(&b) == Ok(true) => {
                AskpassSeam::Available
            }
            _ => AskpassSeam::Unavailable,
        };
        self.load_settings(h);
        self.refresh(h);
        Ok(())
    }

    // ---- reading -------------------------------------------------------

    /// Re-reads every source and publishes profiles, palette entries, the
    /// status segment and the host list of the history search.
    pub fn refresh(&mut self, h: &mut dyn HostApi) {
        self.effective_cache.clear();
        let mut envs = vec![Environment::Native];
        if crate::platform::is_windows() {
            envs.extend(self.settings.wsl.iter().cloned());
        }
        let mut sources = Vec::new();
        for env in envs {
            let (main, base, known) = match &env {
                Environment::Native => (
                    self.paths.main.clone(),
                    self.paths.base.clone(),
                    vec![self.settings.managed_file.clone()],
                ),
                other => (other.main_config(), other.base(), Vec::new()),
            };
            let graph = include::resolve(h, &self.grants, &include::Options { main, base, known });
            let hosts = hosts::inventory(&graph);
            sources.push(Source {
                env: Some(env),
                graph,
                hosts,
            });
        }
        self.sources = sources;
        self.publish(h);
    }

    /// The native source.
    pub fn native(&self) -> Option<&Source> {
        self.sources.first()
    }

    /// The first entry of `alias` (native source).
    pub fn entry(&self, alias: &str) -> Option<&HostEntry> {
        self.native()?.hosts.iter().find(|e| e.alias == alias)
    }

    /// Concrete aliases with their source index, first definition only.
    pub fn aliases(&self) -> Vec<(usize, &HostEntry)> {
        let mut seen = std::collections::BTreeSet::new();
        let mut out = Vec::new();
        for (si, s) in self.sources.iter().enumerate() {
            for e in &s.hosts {
                if seen.insert((si, e.alias.clone())) {
                    out.push((si, e));
                }
            }
        }
        out
    }

    fn row_id(&self, si: usize, alias: &str) -> String {
        match self.sources.get(si).and_then(|s| s.env.as_ref()) {
            Some(Environment::Wsl { distro, .. }) => format!("wsl:{distro}:{alias}"),
            _ => alias.to_owned(),
        }
    }

    fn parse_row_id<'a>(&self, id: &'a str) -> Option<(usize, &'a str)> {
        if let Some(rest) = id.strip_prefix("wsl:") {
            let (d, alias) = rest.split_once(':')?;
            let si = self.sources.iter().position(
                |s| matches!(&s.env, Some(Environment::Wsl { distro, .. }) if distro == d),
            )?;
            return Some((si, alias));
        }
        Some((0, id))
    }

    /// The environment of source `si`.
    fn env_of(&self, si: usize) -> Environment {
        self.sources
            .get(si)
            .and_then(|s| s.env.clone())
            .unwrap_or(Environment::Native)
    }

    /// What the person wants sent to `alias` of source `si`. Hosts of a
    /// WSL distribution never get marks: the plugin cannot run that
    /// distribution's `ssh -G` (only this computer's own ssh), and a
    /// connection that would send marks without it is made plainly.
    pub fn wanted_marks(&self, si: usize, alias: &str) -> SshMarks {
        if si != 0 {
            return SshMarks::Plain;
        }
        self.meta.marks_for(alias)
    }

    /// The group a connection carries (the host's own group, cleaned and
    /// cut to what the host takes).
    fn launch_group(&self, alias: &str) -> Option<String> {
        let g = meta::clean_group(&self.meta.hosts.get(alias)?.group)?;
        Some(cut_bytes(&g, crabitty_plugin_rpc::hosts::MAX_GROUP))
    }

    /// The facts of a connection to `alias` of source `si`: `wanted`
    /// marks only when `ssh -G`'s answer is known and allows them; the
    /// target and jump hosts that answer gave.
    pub fn launch(
        &self,
        si: usize,
        alias: &str,
        wanted: SshMarks,
        eff: Option<&Effective>,
    ) -> SshLaunch {
        let marks = match eff {
            Some(e) if wanted != SshMarks::Plain && effective::plain_reason(e).is_none() => wanted,
            _ => SshMarks::Plain,
        };
        SshLaunch {
            alias: alias.to_owned(),
            wsl_distro: self.env_of(si).wsl_distro(),
            marks,
            target: eff.and_then(effective::target),
            jump: eff.and_then(effective::jump),
            group: self.launch_group(alias),
        }
    }

    /// Runs `ssh -G` for `alias` (no question asked: the caller asked
    /// first when the configuration has `Match exec`) and keeps the
    /// answer until the next reload.
    fn probe(&mut self, h: &mut dyn HostApi, alias: &str) -> Option<Effective> {
        let r = if self.grants.may_spawn("ssh") {
            self.ssh_g(h, alias).ok()
        } else {
            None
        };
        self.effective_cache.insert(alias.to_owned(), r.clone());
        r
    }

    /// The host list of the history search, one line per alias (the
    /// first definition; native hosts first), every host marked or not.
    pub fn search_lines(&self) -> Vec<crate::publish::Line> {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for (si, e) in self.aliases() {
            if !seen.insert(e.alias.clone()) {
                continue;
            }
            let m = self.meta.hosts.get(&e.alias);
            let own = m
                .and_then(|m| meta::clean_group(&m.group))
                .unwrap_or_default();
            let label = self.env_of(si).label();
            let group = match (label.is_empty(), own.is_empty()) {
                (true, _) => own,
                (false, true) => label,
                (false, false) => format!("{label}: {own}"),
            };
            let mut names = vec![e.alias.clone()];
            if let Some(hn) = e.get("hostname") {
                let hn = hn.rsplit('@').next().unwrap_or(hn);
                names.push(hn.to_owned());
            }
            out.push(crate::publish::Line {
                alias: e.alias.clone(),
                group: group.chars().take(meta::MAX_GROUP).collect(),
                env: m.map(|m| m.env.clone()).unwrap_or_default(),
                tags: m.map(|m| m.tags.clone()).unwrap_or_default(),
                // A search reaches hosts through this computer's own ssh,
                // which does not know a WSL distribution's aliases.
                marked: si == 0 && self.meta.in_search(&e.alias),
                names,
            });
        }
        out
    }

    /// Writes the host list of the history search (after a reload and
    /// after every save of `hosts.meta`; not before the first reload).
    fn publish_hosts(&mut self) {
        if self.sources.is_empty() {
            return;
        }
        let bytes = crate::publish::render(
            &self.search_lines(),
            self.paths.ssh_config.as_deref().unwrap_or(""),
        );
        if let Err(e) = crate::publish::write(&mut self.store, &bytes) {
            self.say(format!(
                "Could not save the list of hosts for the history search: {e}"
            ));
        }
    }

    fn publish(&mut self, h: &mut dyn HostApi) {
        let mut profiles: Vec<Profile2> = Vec::new();
        let mut entries = Vec::new();
        let list: Vec<(usize, HostEntry)> = self
            .aliases()
            .into_iter()
            .map(|(si, e)| (si, e.clone()))
            .collect();
        let runs_commands = self.evaluation_runs_commands();
        let mut probes = 0;
        for (si, e) in &list {
            let env = self.env_of(*si);
            let Ok(argv) = env.connect_argv(&e.alias) else {
                continue;
            };
            let m = self.meta.hosts.get(&e.alias);
            let mut keywords = vec![e.target()];
            if let Some(m) = m {
                keywords.push(m.group.clone());
                keywords.push(m.env.clone());
                keywords.extend(m.tags.iter().cloned());
            }
            let keywords = ui::clip(&keywords.join(" "), 256);
            let label = env.label();
            let name = if label.is_empty() {
                e.alias.clone()
            } else {
                format!("{label}: {}", e.alias)
            };
            if name.chars().count() <= limits::PROFILE_NAME
                && !name.contains('/')
                && profiles.len() < limits::PROFILES
            {
                // A profile opens later without the plugin: `ssh -G` is
                // asked now, for marked hosts only and never when it would
                // run `Match exec` lines (then the profile is plain).
                let wanted = self.wanted_marks(*si, &e.alias);
                let eff = if wanted == SshMarks::Plain || runs_commands {
                    None
                } else if let Some(known) = self.effective_cache.get(&e.alias) {
                    known.clone()
                } else if probes < MAX_PROFILE_PROBES {
                    probes += 1;
                    self.probe(h, &e.alias)
                } else {
                    None
                };
                let ssh = self.launch(*si, &e.alias, wanted, eff.as_ref());
                profiles.push(Profile2 {
                    name,
                    argv,
                    cwd: None,
                    env: Vec::new(),
                    keywords: keywords.clone(),
                    theme: None,
                    ssh: Some(ssh),
                });
            }
            let arg = self.row_id(*si, &e.alias);
            if arg.len() <= limits::ARGUMENT && entries.len() < limits::ENTRIES {
                entries.push(ui::Entry {
                    action: "connect".into(),
                    argument: Some(arg),
                    title: ui::clip(&format!("SSH: Connect to {}", e.alias), 128),
                    keywords,
                });
            }
        }
        let r = match ui::set_profiles2(h, profiles.clone()) {
            // A host without API 1.6: the plain profiles.
            Err(e) if e.is_unsupported() => ui::set_profiles(
                h,
                profiles
                    .into_iter()
                    .map(|p| ui::Profile {
                        name: p.name,
                        argv: p.argv,
                        cwd: p.cwd,
                        env: p.env,
                        keywords: p.keywords,
                        theme: p.theme,
                    })
                    .collect(),
            ),
            other => other,
        };
        ok_or_log(&mut self.messages, "profiles", r);
        let r = ui::set_entries(h, entries);
        ok_or_log(&mut self.messages, "palette", r);
        let problems = self.attention().len();
        let (text, tooltip) = status_text(list.len(), problems);
        let r = ui::set_status(
            h,
            "summary",
            Some(ui::Status {
                text,
                tooltip: Some(tooltip),
                action: Some("hosts".into()),
                tone: if problems > 0 {
                    Tone::Warning
                } else {
                    Tone::Normal
                },
            }),
        );
        ok_or_log(&mut self.messages, "status", r);
        self.publish_hosts();
    }

    /// What needs the user's attention in every source: problems reading
    /// the configuration, and lines that run commands.
    pub fn attention(&self) -> Vec<Attention> {
        let mut out = Vec::new();
        for s in &self.sources {
            let label = s.env.as_ref().map(Environment::label).unwrap_or_default();
            let named = |t: String| {
                if label.is_empty() {
                    t
                } else {
                    format!("{label}: {t}")
                }
            };
            for p in &s.graph.problems {
                let (title, detail) = p.explain(&ui::show_path);
                out.push(Attention {
                    title: named(title),
                    detail,
                });
            }
            for (f, l, what) in s.graph.command_directives() {
                let file = &s.graph.files[f];
                let shown = ui::show_path(&file.path);
                let (name, when) = match what.as_str() {
                    "proxycommand" => ("ProxyCommand", "when you connect"),
                    "localcommand" => ("LocalCommand", "after you connect"),
                    "knownhostscommand" => ("KnownHostsCommand", "when you connect"),
                    _ => ("Match exec", "each time ssh reads your SSH config"),
                };
                out.push(Attention {
                    title: named(block_name(&file.doc, l).unwrap_or_else(|| shown.clone())),
                    detail: format!(
                        "{name} runs a program {when} ({shown}, line {}). Remove it if you did not add it yourself.",
                        l + 1
                    ),
                });
            }
        }
        out
    }

    /// [`Self::attention`] as one line each (logs and tests).
    pub fn problems(&self) -> Vec<String> {
        self.attention()
            .into_iter()
            .map(|a| format!("{}: {}", a.title, a.detail))
            .collect()
    }

    // ---- actions -------------------------------------------------------

    /// `guest.run-action`.
    pub fn run_action(
        &mut self,
        h: &mut dyn HostApi,
        id: &str,
        argument: Option<&str>,
        window: Option<u64>,
    ) -> Result<(), String> {
        if self.sources.is_empty() {
            self.refresh(h);
        }
        match (id, argument) {
            ("connect", Some(arg)) => self.connect(h, arg, Placement::NewTab, window),
            ("connect", None) => self.pick_and_connect(h, Placement::NewTab, window),
            ("attach", Some(arg)) => self.attach_sessions(h, arg, window),
            ("attach", None) => self.pick_and_attach(h, window),
            ("hosts", _) => self.show_hosts(h),
            ("add-host", _) => self.show_form(h, None, None),
            ("new-key", _) => self.show_key_form(h, None),
            ("agent-keys", _) => self.show_agent(h),
            ("check", Some(alias)) => self.check(h, alias),
            ("search-group", arg) => self.group_action(h, GroupMark::Search, arg, window),
            ("marks-group", arg) => self.group_action(h, GroupMark::Marks, arg, window),
            ("reload", _) => {
                self.refresh(h);
                Ok(())
            }
            (other, _) => Err(format!("Unknown action {other}.")),
        }
    }

    /// Opens a pane connected to the host through `terminal3.open-ssh`:
    /// the host builds `ssh -- <alias>` (or, for a WSL source, `wsl.exe -d
    /// <distro> -- ssh -- <alias>`), with the command marks when the
    /// person switched them on for the host or its group and `ssh -G`
    /// says its settings allow a command at login. When `ssh -G` would run
    /// `Match exec` lines the person is asked first; declined, refused or
    /// failed, the host is connected plainly.
    pub fn connect(
        &mut self,
        h: &mut dyn HostApi,
        row: &str,
        placement: Placement,
        window: Option<u64>,
    ) -> Result<(), String> {
        let (si, alias) = self.parse_row_id(row).ok_or(GONE)?;
        let alias = alias.to_owned();
        crate::alias::validate(&alias).map_err(|e| e.0.to_owned())?;
        let wanted = self.wanted_marks(si, &alias);
        if wanted != SshMarks::Plain
            && self.grants.may_spawn("ssh")
            && self.evaluation_runs_commands()
        {
            let id = ui::open_prompt(
                h,
                window,
                Prompt::Confirm(ui::ConfirmPrompt {
                    title: "Run the Match exec commands?".into(),
                    detail: format!(
                        "Your SSH config has Match exec lines. To check that command marks can be sent to {alias}, ssh -G runs those commands. If you decline, {alias} is connected without command marks."
                    ),
                    accept_label: "Run ssh -G".into(),
                    destructive: false,
                }),
            )
            .map_err(|e| e.to_string())?;
            self.prompts
                .insert(id, Intent::ConnectMarks(row.to_owned(), placement, window));
            return Ok(());
        }
        let eff = if wanted == SshMarks::Plain {
            None
        } else {
            self.probe(h, &alias)
        };
        self.open_connection(h, si, &alias, wanted, eff.as_ref(), placement, window)
    }

    /// The answer to the `Match exec` question of a connection: `run`
    /// runs `ssh -G` and connects as it allows; declined, connects
    /// without command marks.
    fn connect_answered(
        &mut self,
        h: &mut dyn HostApi,
        row: &str,
        placement: Placement,
        window: Option<u64>,
        run: bool,
    ) -> Result<(), String> {
        let (si, alias) = self.parse_row_id(row).ok_or(GONE)?;
        let alias = alias.to_owned();
        crate::alias::validate(&alias).map_err(|e| e.0.to_owned())?;
        let wanted = if run {
            self.wanted_marks(si, &alias)
        } else {
            SshMarks::Plain
        };
        let eff = if wanted == SshMarks::Plain {
            None
        } else {
            self.probe(h, &alias)
        };
        self.open_connection(h, si, &alias, wanted, eff.as_ref(), placement, window)
    }

    /// Opens the pane of a connection whose `ssh -G` answer is known (or
    /// not needed).
    #[allow(clippy::too_many_arguments)]
    fn open_connection(
        &mut self,
        h: &mut dyn HostApi,
        si: usize,
        alias: &str,
        wanted: SshMarks,
        eff: Option<&Effective>,
        placement: Placement,
        window: Option<u64>,
    ) -> Result<(), String> {
        let launch = self.launch(si, alias, wanted, eff);
        if wanted != SshMarks::Plain && launch.marks == SshMarks::Plain {
            let why = match eff.and_then(effective::plain_reason) {
                Some(k) => format!("its SSH settings ({k}) do not allow a command at login"),
                None => "ssh -G could not be run for it".to_owned(),
            };
            self.say(format!(
                "{alias} was connected without command marks, because {why}."
            ));
        }
        let env = self.env_of(si);
        let alias = alias.to_owned();
        let opened = match ui::open_ssh(
            h,
            SshOpen {
                launch,
                placement: placement.wire(),
                window,
            },
        ) {
            // A host without API 1.6: the plain argv.
            Err(e) if e.is_unsupported() => {
                let argv = env.connect_argv(&alias).map_err(|e| e.0.to_owned())?;
                ui::open_pane(
                    h,
                    OpenRequest {
                        profile: None,
                        argv: Some(argv),
                        cwd: None,
                        placement,
                        window,
                    },
                )
            }
            other => other,
        };
        match opened {
            Ok(_) => {
                self.meta
                    .hosts
                    .entry(alias.clone())
                    .or_default()
                    .last_connected = Some(now_secs());
                self.save_meta();
                Ok(())
            }
            Err(e) => {
                let m = format!("Could not open a pane for {alias}: {e}");
                self.say(m.clone());
                Err(m)
            }
        }
    }

    fn pick_and_connect(
        &mut self,
        h: &mut dyn HostApi,
        placement: Placement,
        window: Option<u64>,
    ) -> Result<(), String> {
        let items: Vec<PickItem> = self
            .aliases()
            .into_iter()
            .take(limits::PICK)
            .map(|(si, e)| PickItem {
                id: self.row_id(si, &e.alias),
                title: ui::clip(&e.alias, 128),
                detail: Some(ui::clip(&address(e), 128)),
                keywords: self
                    .meta
                    .hosts
                    .get(&e.alias)
                    .map(|m| format!("{} {} {}", m.group, m.env, m.tags.join(" ")))
                    .unwrap_or_default(),
            })
            .collect();
        if items.is_empty() {
            return self.show_hosts(h);
        }
        let id = ui::open_prompt(h, window, Prompt::Pick(items)).map_err(|e| e.to_string())?;
        self.prompts
            .insert(id, Intent::ConnectPick(placement, window));
        Ok(())
    }

    // ---- marks ---------------------------------------------------------

    /// Every group name in use: hosts' groups and groups with a mark.
    pub fn group_names(&self) -> Vec<String> {
        let mut set: BTreeSet<String> = self
            .meta
            .hosts
            .values()
            .filter_map(|m| meta::clean_group(&m.group))
            .collect();
        set.extend(self.meta.groups.keys().cloned());
        set.into_iter().collect()
    }

    /// "SSH: Include a group in history search…" and "SSH: Send command
    /// marks to a group…": without a group, asks which; on a group that
    /// already has the mark, asks to switch it off.
    pub fn group_action(
        &mut self,
        h: &mut dyn HostApi,
        which: GroupMark,
        group: Option<&str>,
        window: Option<u64>,
    ) -> Result<(), String> {
        let Some(group) = group else {
            let names = self.group_names();
            if names.is_empty() {
                return Err(
                    "No host has a group yet. Give hosts a group in SSH: Manage hosts first."
                        .into(),
                );
            }
            let items: Vec<PickItem> = names
                .into_iter()
                .take(limits::PICK)
                .map(|g| {
                    let on = has(self.meta.group(&g), which);
                    PickItem {
                        id: g.clone(),
                        title: ui::clip(&g, 128),
                        detail: on.then(|| {
                            let d = match which {
                                GroupMark::Search => "In history search",
                                GroupMark::Marks => "Command marks are sent",
                            };
                            d.to_owned()
                        }),
                        keywords: String::new(),
                    }
                })
                .collect();
            let id = ui::open_prompt(h, window, Prompt::Pick(items)).map_err(|e| e.to_string())?;
            self.prompts.insert(id, Intent::GroupPick(which, window));
            return Ok(());
        };
        let g = meta::clean_group(group)
            .ok_or_else(|| "Enter a group name of 1 to 64 characters.".to_owned())?;
        if has(self.meta.group(&g), which) {
            let (title, detail, accept) = match which {
                GroupMark::Search => (
                    format!("Take group {g} out of history search?"),
                    format!(
                        "Every host in group {g} is in history search now. Hosts you included one by one stay in it."
                    ),
                    "Take out",
                ),
                GroupMark::Marks => (
                    format!("Stop sending command marks to group {g}?"),
                    format!(
                        "Command marks are sent to every host in group {g} now. Hosts whose Command marks are set to On keep them."
                    ),
                    "Stop sending",
                ),
            };
            let id = ui::open_prompt(
                h,
                window,
                Prompt::Confirm(ui::ConfirmPrompt {
                    title: ui::clip(&title, limits::TITLE),
                    detail,
                    accept_label: accept.into(),
                    destructive: false,
                }),
            )
            .map_err(|e| e.to_string())?;
            self.prompts.insert(id, Intent::GroupOff(which, g));
            return Ok(());
        }
        self.set_group_mark(h, which, &g, true)
    }

    /// Sets one mark of a group, saves, republishes and says so.
    fn set_group_mark(
        &mut self,
        h: &mut dyn HostApi,
        which: GroupMark,
        g: &str,
        on: bool,
    ) -> Result<(), String> {
        if !self.meta.set_group(g, which, on) {
            return Err(format!(
                "The SSH manager keeps marks for at most {} groups.",
                meta::MAX_GROUPS
            ));
        }
        self.save_meta();
        self.publish(h);
        let (title, body) = match (which, on) {
            (GroupMark::Search, true) => (
                "History search",
                format!("Every host in group {g} is now in history search."),
            ),
            (GroupMark::Search, false) => (
                "History search",
                format!(
                    "Group {g} is no longer in history search. Hosts you included one by one stay in it."
                ),
            ),
            (GroupMark::Marks, true) => (
                "Command marks",
                format!(
                    "Command marks are now sent to every host in group {g} when you connect from the SSH Manager."
                ),
            ),
            (GroupMark::Marks, false) => (
                "Command marks",
                format!(
                    "Command marks are no longer sent to group {g}. Hosts whose Command marks are set to On keep them."
                ),
            ),
        };
        let r = ui::notify(h, title, &body, ui::Urgency::Low);
        ok_or_log(&mut self.messages, "notify", r);
        self.say(body);
        Ok(())
    }

    /// `terminal3-guest.on-ssh-marks-failed`: the host's command marks did
    /// not work on a pane the plugin opened. A host that had them through
    /// its group (or `auto`) is set to `auto-off` and connects plainly
    /// from now on; a host set to On (or Windows) keeps its setting and
    /// the person is told once what to do.
    pub fn on_ssh_marks_failed(&mut self, h: &mut dyn HostApi, pane: u64, alias: &str) {
        let _ = pane;
        if crate::alias::validate(alias).is_err() || self.entry(alias).is_none() {
            return;
        }
        match self.meta.hosts.get(alias).and_then(|m| m.marks) {
            Some(MarkMode::On | MarkMode::PowerShell) => {
                if self.told_marks_failed.insert(alias.to_owned()) {
                    let body = format!(
                        "Command marks did not work on {alias}. Set Command marks to Off for it to connect without them."
                    );
                    let r = ui::notify(h, "Command marks", &body, ui::Urgency::Normal);
                    ok_or_log(&mut self.messages, "notify", r);
                    self.say(body);
                }
            }
            Some(MarkMode::Auto) | None => {
                if self.meta.marks_for(alias) == SshMarks::Plain {
                    return;
                }
                self.meta.hosts.entry(alias.to_owned()).or_default().marks =
                    Some(MarkMode::AutoOff);
                self.save_meta();
                self.publish(h);
                self.say(format!(
                    "Command marks did not work on {alias}, so it is connected without them from now on."
                ));
            }
            Some(MarkMode::Off | MarkMode::AutoOff) => {}
        }
    }

    // ---- sessions on a host (remote-sessions spec 10.1) ----------------

    /// "Attach sessions" without a host: asks which (hosts of this
    /// machine's own ssh only).
    fn pick_and_attach(&mut self, h: &mut dyn HostApi, window: Option<u64>) -> Result<(), String> {
        let items: Vec<PickItem> = self
            .aliases()
            .into_iter()
            .filter(|(si, _)| *si == 0)
            .take(limits::PICK)
            .map(|(_, e)| PickItem {
                id: e.alias.clone(),
                title: ui::clip(&e.alias, 128),
                detail: Some(ui::clip(&address(e), 128)),
                keywords: String::new(),
            })
            .collect();
        if items.is_empty() {
            return self.show_hosts(h);
        }
        let id = ui::open_prompt(h, window, Prompt::Pick(items)).map_err(|e| e.to_string())?;
        self.prompts.insert(id, Intent::AttachHostPick(window));
        Ok(())
    }

    /// "Attach sessions" on a host: lists its sessions through `ssh` in
    /// batch mode and asks which to open (or a new one); see
    /// [`crate::sessions`]. A host that cannot be listed (no daemon yet, a
    /// password needed, unreachable) still offers its most recent session
    /// and a new one, with the reason.
    pub fn attach_sessions(
        &mut self,
        h: &mut dyn HostApi,
        row: &str,
        window: Option<u64>,
    ) -> Result<(), String> {
        let (si, alias) = self.parse_row_id(row).ok_or(GONE)?;
        if si != 0 {
            return Err(
                "Sessions can be attached only on hosts of this computer's own SSH config.".into(),
            );
        }
        let alias = alias.to_owned();
        crate::alias::validate(&alias).map_err(|e| e.0.to_owned())?;
        if !self
            .grants
            .pane_open
            .iter()
            .any(|p| p == crabitty_brand::BINARY_NAME)
        {
            return Err("The SSH manager is not allowed to open session windows.".into());
        }
        let (sessions, note) = self.list_sessions(h, &alias);
        let mut items: Vec<PickItem> = sessions
            .iter()
            .take(sessions::MAX_SESSIONS)
            .map(|s| PickItem {
                id: Target::Session(s.name.clone()).id(),
                title: ui::clip(&s.name, 128),
                detail: Some(ui::clip(&s.detail(), 128)),
                keywords: String::new(),
            })
            .collect();
        let why = note.as_deref().map(|n| ui::clip(n, 128));
        if note.is_some() {
            items.push(PickItem {
                id: Target::MostRecent.id(),
                title: format!("Most recent session on {}", ui::clip(&alias, 96)),
                detail: why.clone(),
                keywords: String::new(),
            });
        }
        items.push(PickItem {
            id: Target::New.id(),
            title: format!("New session on {}", ui::clip(&alias, 96)),
            detail: why,
            keywords: String::new(),
        });
        if let Some(n) = &note {
            self.say(format!("Sessions on {alias} were not listed: {n}"));
        }
        let id = ui::open_prompt(h, window, Prompt::Pick(items)).map_err(|e| e.to_string())?;
        self.prompts.insert(id, Intent::AttachPick(alias, window));
        Ok(())
    }

    /// The host's sessions, or why there are none to show.
    fn list_sessions(
        &mut self,
        h: &mut dyn HostApi,
        alias: &str,
    ) -> (Vec<sessions::RemoteSession>, Option<String>) {
        if !self.grants.may_spawn("ssh") {
            return (Vec::new(), Some(NO_SSH.into()));
        }
        let args = match sessions::list_args(self.paths.ssh_config.as_deref(), alias) {
            Ok(a) => a,
            Err(e) => return (Vec::new(), Some(e.0.to_owned())),
        };
        let out = match h.run(&Command {
            program: "ssh".into(),
            args,
            timeout_ms: 30_000,
            ..Command::default()
        }) {
            Ok(o) => o,
            Err(e) => return (Vec::new(), Some(e.to_string())),
        };
        match out.code {
            Some(0) => match sessions::parse_list(&out.stdout) {
                Ok(list) if list.is_empty() => (list, Some("No sessions there yet".into())),
                Ok(list) => (list, None),
                Err(e) => (Vec::new(), Some(e)),
            },
            Some(sessions::NOT_RUNNING) => (
                Vec::new(),
                Some("The session daemon is not running there yet".into()),
            ),
            Some(sessions::NOT_FOUND) => (
                Vec::new(),
                Some(format!(
                    "{} is not installed there, or not on its PATH",
                    crabitty_brand::BINARY_NAME
                )),
            ),
            _ => {
                let d = if out.timed_out {
                    classify::classify(b"Connection timed out")
                } else {
                    classify::classify(&out.stderr)
                };
                (Vec::new(), Some(d.summary().to_owned()))
            }
        }
    }

    /// Opens the chosen session of `alias` in a session window: a tab
    /// running the launcher's `attach --window` (or `new --window`), which
    /// hands the window to the running application and exits.
    fn open_session(
        &mut self,
        h: &mut dyn HostApi,
        alias: &str,
        item: &str,
        window: Option<u64>,
    ) -> Result<(), String> {
        let target = Target::from_id(item).ok_or("That choice is no longer offered.")?;
        let argv = sessions::open_argv(alias, &target).map_err(|e| e.0.to_owned())?;
        match ui::open_pane(
            h,
            OpenRequest {
                profile: None,
                argv: Some(argv),
                cwd: None,
                placement: Placement::NewTab,
                window,
            },
        ) {
            Ok(_) => {
                self.meta
                    .hosts
                    .entry(alias.to_owned())
                    .or_default()
                    .last_connected = Some(now_secs());
                self.save_meta();
                Ok(())
            }
            Err(e) => {
                let m = format!("Could not open a session window for {alias}: {e}");
                self.say(m.clone());
                Err(m)
            }
        }
    }

    // ---- the host list -------------------------------------------------

    /// The heading a host is listed under: its group if the user gave it
    /// one, else the file it is defined in (home folder as `~`). Never
    /// empty, so no host lands under a heading the plugin did not choose.
    fn group_of(&self, si: usize, e: &HostEntry) -> String {
        let src = &self.sources[si];
        let env = src.env.as_ref().map(Environment::label).unwrap_or_default();
        let base = match self
            .meta
            .hosts
            .get(&e.alias)
            .filter(|m| !m.group.trim().is_empty())
        {
            Some(m) => m.group.clone(),
            None => src
                .graph
                .files
                .get(e.file)
                .or_else(|| src.graph.files.first())
                .map(|f| ui::show_path(&f.path))
                .filter(|p| !p.is_empty())
                .unwrap_or_else(|| ui::show_path(&self.paths.main)),
        };
        ui::clip(
            &if env.is_empty() {
                base
            } else {
                format!("{env}: {base}")
            },
            limits::GROUP,
        )
    }

    /// The detail line of a host's row: where it connects, when it was
    /// last used, its jump hosts and the last check's result, as far as
    /// each is known.
    fn host_detail(&self, e: &HostEntry, now: u64) -> String {
        let mut parts = Vec::new();
        let addr = address(e);
        if addr != e.alias {
            parts.push(addr);
        }
        if let Some(t) = self.meta.hosts.get(&e.alias).and_then(|m| m.last_connected) {
            parts.push(format!("used {}", format_age(now.saturating_sub(t))));
        }
        let jumps = e.jump_hosts();
        if !jumps.is_empty() {
            parts.push(format!("via {}", jumps.join(", then ")));
        }
        if let Some(d) = self.diagnoses.get(&e.alias) {
            parts.push(match d.rule {
                Some(r) => format!("last check: {}", lower_first(r.title)),
                None => "last check failed".to_owned(),
            });
        }
        parts.join(" · ")
    }

    /// The rows of the host list (bounded by the panel limits): what needs
    /// attention first, then the hosts in the order ssh reads them, under
    /// their group or file, then a row for hosts that did not fit. A
    /// filter asks for hosts, so the attention rows are left out while one
    /// is set (the status item still says they exist).
    pub fn host_rows(&self) -> Vec<ListRow> {
        let mut rows = Vec::new();
        let all = self.aliases();
        let shown: Vec<_> = all
            .iter()
            .filter(|(_, e)| hosts::matches_query(e, self.meta.hosts.get(&e.alias), &self.filter))
            .collect();
        let attention = if self.filter.is_empty() {
            self.attention()
        } else {
            Vec::new()
        };
        for (i, a) in attention.iter().take(100).enumerate() {
            rows.push(ListRow {
                id: format!("!problem:{i}"),
                title: ui::clip(&a.title, limits::ROW_TITLE),
                detail: Some(ui::clip(&a.detail, limits::ROW_DETAIL)),
                group: Some(NEEDS_ATTENTION.into()),
                badges: Vec::new(),
                tone: Tone::Warning,
            });
        }
        let room = limits::ROWS - attention.len().min(100) - 1;
        let now = now_secs();
        for (si, e) in shown.iter().take(room) {
            let m = self.meta.hosts.get(&e.alias);
            let mut badges = Vec::new();
            if e.conditional {
                badges.push("conditional".to_owned());
            }
            // The marks first: the panel shows only four badges.
            if *si == 0 && self.meta.in_search(&e.alias) {
                badges.push(BADGE_SEARCH.to_owned());
            }
            if self.wanted_marks(*si, &e.alias) != SshMarks::Plain {
                badges.push(BADGE_MARKS.to_owned());
            }
            if let Some(m) = m {
                if !m.env.is_empty() {
                    badges.push(m.env.clone());
                }
                badges.extend(m.tags.iter().cloned());
            }
            let badges: Vec<String> = badges
                .into_iter()
                .take(limits::BADGES)
                .map(|b| ui::clip(&b, limits::BADGE))
                .collect();
            let diag = self.diagnoses.get(&e.alias);
            let tone = match diag.map(Diagnosis::id) {
                Some("hostkey.changed" | "hostkey.revoked") => Tone::Error,
                Some(_) => Tone::Warning,
                None => Tone::Normal,
            };
            let detail = self.host_detail(e, now);
            rows.push(ListRow {
                id: self.row_id(*si, &e.alias),
                title: ui::clip(&e.alias, limits::ROW_TITLE),
                detail: (!detail.is_empty()).then(|| ui::clip(&detail, limits::ROW_DETAIL)),
                group: Some(self.group_of(*si, e)),
                badges,
                tone,
            });
        }
        if shown.len() > room {
            let more = shown.len() - room;
            rows.push(ListRow {
                id: "!more".into(),
                title: if more == 1 {
                    "1 more host is not shown".to_owned()
                } else {
                    format!("{more} more hosts are not shown")
                },
                detail: Some("Type in the filter to narrow the list.".into()),
                group: Some("Not shown".into()),
                badges: Vec::new(),
                tone: Tone::Normal,
            });
        }
        rows
    }

    /// Shows (or refreshes) the host list.
    pub fn show_hosts(&mut self, h: &mut dyn HostApi) -> Result<(), String> {
        let rows = self.host_rows();
        let title = if self.filter.is_empty() {
            "SSH hosts".to_owned()
        } else {
            format!("SSH hosts matching {}", self.filter)
        };
        let actions = vec![
            Button::new("connect", "Connect", Tone::Accent),
            Button::new("split", "Connect in split", Tone::Normal),
            Button::new("edit", "Edit", Tone::Normal),
            Button::new("duplicate", "Duplicate", Tone::Normal),
            Button::new("delete", "Delete", Tone::Error),
            Button::new("check", "Test connection", Tone::Normal),
            Button::new("effective", "Details", Tone::Normal),
            Button::new("attach", "Attach sessions", Tone::Normal),
        ];
        let buttons = vec![
            Button::new("add", "Add host", Tone::Accent),
            Button::new("filter", "Filter…", Tone::Normal),
            Button::new("reload", "Reload", Tone::Normal),
            Button::new("agent", "Agent keys", Tone::Normal),
            Button::new("key", "New key", Tone::Normal),
        ];
        ui::show_list(h, panels::HOSTS, &title, rows, actions, buttons).map_err(|e| e.to_string())
    }

    // ---- the form ------------------------------------------------------

    fn writable(&self, path: &str) -> bool {
        self.grants.may_write(path) != Some(false)
    }

    fn form_fields(
        &self,
        e: Option<&HostEntry>,
        new_alias: Option<String>,
        values: Option<&FormEvent>,
        errors: &BTreeMap<&str, String>,
    ) -> Vec<Field> {
        let m = e
            .and_then(|e| self.meta.hosts.get(&e.alias))
            .cloned()
            .unwrap_or_default();
        let from_entry = |k: &str| e.and_then(|e| e.get(k)).unwrap_or("").to_owned();
        // The group the two group toggles name: the one in the form.
        let group_now = meta::clean_group(
            &values.map_or_else(|| m.group.clone(), |v| v.get("group").to_owned()),
        );
        let group_marks = group_now
            .as_deref()
            .map(|g| self.meta.group(g))
            .unwrap_or_default();
        let marks_value = match m.marks {
            None | Some(MarkMode::Auto) => "auto",
            Some(MarkMode::On) => "on",
            Some(MarkMode::Off | MarkMode::AutoOff) => "off",
            Some(MarkMode::PowerShell) => "powershell",
        };
        let initial: BTreeMap<&str, String> = [
            (
                "alias",
                new_alias.unwrap_or_else(|| e.map(|e| e.alias.clone()).unwrap_or_default()),
            ),
            ("hostname", from_entry("hostname")),
            ("user", from_entry("user")),
            ("port", from_entry("port")),
            ("identity", from_entry("identityfile")),
            ("jump", from_entry("proxyjump")),
            (
                "identities_only",
                e.map_or(self.settings.identities_only, |e| {
                    e.get("identitiesonly")
                        .is_some_and(|v| v.eq_ignore_ascii_case("yes"))
                })
                .to_string(),
            ),
            ("agent", from_entry("identityagent")),
            ("group", m.group.clone()),
            ("search", m.search.to_string()),
            ("search_group", group_marks.search.to_string()),
            ("marks", marks_value.to_owned()),
            ("marks_group", group_marks.marks.to_string()),
            ("tags", m.tags.join(", ")),
            ("env", m.env.clone()),
            ("notes", m.notes.clone()),
        ]
        .into_iter()
        .collect();
        let val = |k: &str| -> String {
            values
                .map(|v| v.get(k).to_owned())
                .unwrap_or_else(|| initial.get(k).cloned().unwrap_or_default())
        };
        let mut agent_choices = vec![(String::new(), "Default agent".to_owned())];
        for (label, path) in keys::known_agents(crate::platform::is_windows()) {
            let found = if self.agents_found.iter().any(|p| p == path) {
                " (found)"
            } else {
                ""
            };
            agent_choices.push((path.to_owned(), format!("{label}{found}")));
        }
        agent_choices.push(("none".into(), "No agent".into()));
        let current_agent = val("agent");
        if !current_agent.is_empty() && !agent_choices.iter().any(|(v, _)| *v == current_agent) {
            agent_choices.push((current_agent.clone(), current_agent.clone()));
        }
        let mut env_choices = vec![(String::new(), "None".to_owned())];
        env_choices.extend(
            meta::ENVIRONMENTS
                .iter()
                .map(|e| ((*e).to_owned(), (*e).to_owned())),
        );
        let f = |id: &str, label: &str, help: Option<&str>, kind: FieldKind| Field {
            id: id.into(),
            label: label.into(),
            help: help.map(str::to_owned),
            value: match kind {
                FieldKind::Multiline => ui::clip_block(&val(id), limits::MULTILINE),
                _ => ui::clip(&val(id), limits::VALUE),
            },
            kind,
            error: errors.get(id).cloned(),
        };
        let marks_choices = vec![
            ("auto".to_owned(), "As the group".to_owned()),
            ("on".to_owned(), "On".to_owned()),
            ("off".to_owned(), "Off".to_owned()),
            ("powershell".to_owned(), "Windows (PowerShell)".to_owned()),
        ];
        let mut marks_fields = vec![f(
            "search",
            "Include in history search",
            Some(SEARCH_HELP),
            FieldKind::Toggle,
        )];
        if let Some(g) = &group_now {
            marks_fields.push(f(
                "search_group",
                &format!("Include every host in group {g} in history search"),
                None,
                FieldKind::Toggle,
            ));
        }
        marks_fields.push(f(
            "marks",
            "Command marks",
            Some(MARKS_HELP),
            FieldKind::Choice(marks_choices),
        ));
        if let Some(g) = &group_now {
            marks_fields.push(f(
                "marks_group",
                &format!("Send command marks to every host in group {g}"),
                None,
                FieldKind::Toggle,
            ));
        }
        let mut fields = vec![
            f(
                "alias",
                "Alias",
                Some("The name you connect with (Host)."),
                FieldKind::Text(false),
            ),
            f(
                "hostname",
                "Host name",
                Some("The server's name or IP address (HostName)."),
                FieldKind::Text(false),
            ),
            f("user", "User", None, FieldKind::Text(false)),
            f(
                "port",
                "Port",
                Some("Leave empty for port 22."),
                FieldKind::Text(false),
            ),
            f(
                "identity",
                "Identity file",
                Some("Path of the private key. The SSH manager never reads it."),
                FieldKind::Text(false),
            ),
            f(
                "jump",
                "Jump hosts",
                Some("ProxyJump. One or more [user@]host[:port], separated by commas."),
                FieldKind::Text(false),
            ),
            f(
                "identities_only",
                "Only offer this key (IdentitiesOnly)",
                None,
                FieldKind::Toggle,
            ),
            f(
                "agent",
                "Agent (IdentityAgent)",
                None,
                FieldKind::Choice(agent_choices),
            ),
            f(
                "group",
                "Group",
                Some(
                    "Lists the host under this heading. Kept by the SSH manager, not in your SSH config.",
                ),
                FieldKind::Text(false),
            ),
        ];
        fields.extend(marks_fields);
        fields.extend([
            f(
                "tags",
                "Tags",
                Some("Separated by commas."),
                FieldKind::Text(false),
            ),
            f("env", "Environment", None, FieldKind::Choice(env_choices)),
            f("notes", "Notes", None, FieldKind::Multiline),
        ]);
        fields
    }

    /// Probes the known agent sockets by path through the broker
    /// (`fs.stat`; only paths the plugin may read are asked for).
    pub fn detect_agents(&mut self, h: &mut dyn HostApi) {
        self.agents_found = keys::known_agents(crate::platform::is_windows())
            .into_iter()
            .map(|(_, p)| p)
            .filter(|p| self.grants.may_read(p) != Some(false) && h.stat(p).is_ok())
            .map(str::to_owned)
            .collect();
    }

    /// Shows the add/edit form: `alias` = the host to edit (`None`: add);
    /// `duplicate_of` prefills from another host.
    pub fn show_form(
        &mut self,
        h: &mut dyn HostApi,
        alias: Option<&str>,
        duplicate_of: Option<&str>,
    ) -> Result<(), String> {
        let (entry, new_alias, title) = match (alias, duplicate_of) {
            (Some(a), _) => {
                let e = self.entry(a).cloned().ok_or(GONE)?;
                self.editing = Some((e.alias.clone(), e.header));
                (Some(e), None, format!("Edit {a}"))
            }
            (None, Some(d)) => {
                let e = self.entry(d).cloned().ok_or(GONE)?;
                self.editing = None;
                (Some(e), Some(format!("{d}-copy")), format!("Duplicate {d}"))
            }
            (None, None) => {
                self.editing = None;
                (None, None, "Add host".to_owned())
            }
        };
        self.detect_agents(h);
        let mut errors = BTreeMap::new();
        if let Some(e) = entry.as_ref().filter(|_| alias.is_some()) {
            let path = &self.sources[0].graph.files[e.file].path;
            if !self.writable(path) {
                errors.insert(
                    "alias",
                    format!(
                        "Defined in {}, which the SSH manager may not change. Only group, tags, environment and notes are saved. Use Duplicate to make a copy you can edit.",
                        ui::show_path(path)
                    ),
                );
            }
        }
        let fields = self.form_fields(entry.as_ref(), new_alias, None, &errors);
        ui::show_form(
            h,
            panels::EDIT,
            &title,
            fields,
            vec![
                Button::new("save", "Review and save", Tone::Accent),
                Button::new("cancel", "Cancel", Tone::Normal),
            ],
        )
        .map_err(|e| e.to_string())
    }

    /// Validates a submitted form; returns the options to write and the
    /// errors per field.
    pub fn validate_form(
        &self,
        v: &FormEvent,
        editing: Option<&str>,
    ) -> Result<Planned, FieldErrors> {
        let mut err: BTreeMap<&'static str, String> = BTreeMap::new();
        let alias = v.get("alias").trim().to_owned();
        if let Err(e) = crate::alias::validate(&alias) {
            err.insert("alias", e.0.to_owned());
        } else if editing != Some(alias.as_str())
            && let Some(other) = self.entry(&alias)
        {
            let f = &self.sources[0].graph.files[other.file].path;
            err.insert(
                "alias",
                format!(
                    "{alias} is already defined in {}, line {}.",
                    ui::show_path(f),
                    other.header + 1
                ),
            );
        }
        let simple = |s: &str| {
            s.chars()
                .all(|c| c.is_ascii_alphanumeric() || ".-_:[]%".contains(c))
        };
        let hostname = v.get("hostname").trim().to_owned();
        if !hostname.is_empty()
            && (hostname.starts_with('-') || !simple(&hostname) || hostname.len() > 255)
        {
            err.insert(
                "hostname",
                "Use only letters, digits, dots, dashes, underscores, colons and brackets.".into(),
            );
        }
        let user = v.get("user").trim().to_owned();
        if !user.is_empty()
            && (user.starts_with('-')
                || user.len() > 64
                || !user
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "._-@\\$".contains(c)))
        {
            err.insert(
                "user",
                "Use only letters, digits, dots, underscores, dashes and @.".into(),
            );
        }
        let port = v.get("port").trim().to_owned();
        if !port.is_empty() && !matches!(port.parse::<u32>(), Ok(1..=65535)) {
            err.insert("port", "Enter a number from 1 to 65535.".into());
        }
        let identity = v.get("identity").trim().to_owned();
        if !identity.is_empty()
            && (identity.len() > 1024
                || identity.contains('"')
                || identity.chars().any(char::is_control)
                || identity.starts_with('-'))
        {
            err.insert(
                "identity",
                "Enter a file path without quotes or control characters.".into(),
            );
        }
        let jump = v.get("jump").trim().to_owned();
        if !jump.is_empty()
            && (jump.starts_with('-')
                || !jump
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "@.:_,[]-".contains(c))
                || jump
                    .split(',')
                    .any(|j| j.trim().starts_with('-') || j.trim().is_empty()))
        {
            err.insert(
                "jump",
                "Enter one or more [user@]host[:port], separated by commas.".into(),
            );
        }
        let agent = v.get("agent").trim().to_owned();
        if !agent.is_empty()
            && (agent.contains('"') || agent.chars().any(char::is_control) || agent.len() > 1024)
        {
            err.insert("agent", "Enter the path of a socket or pipe.".into());
        }
        let env = v.get("env").trim().to_owned();
        if !env.is_empty() && !meta::ENVIRONMENTS.contains(&env.as_str()) {
            err.insert("env", "Choose prod, stage or lab.".into());
        }
        let notes = v.get("notes");
        if notes.len() > meta::MAX_NOTES {
            err.insert("notes", format!("At most {} characters.", meta::MAX_NOTES));
        }
        if !matches!(v.get("marks"), "" | "auto" | "on" | "off" | "powershell") {
            err.insert("marks", "Choose one of the settings offered.".into());
        }
        if !err.is_empty() {
            return Err(err);
        }
        let ids_only = v.get("identities_only") == "true";
        let mut opts: Vec<(String, Vec<String>)> = Vec::new();
        let mut put = |k: &str, val: &str| {
            opts.push((
                k.to_owned(),
                if val.is_empty() {
                    Vec::new()
                } else {
                    vec![val.to_owned()]
                },
            ));
        };
        put("HostName", &hostname);
        put("User", &user);
        put("Port", &port);
        put("IdentityFile", &identity);
        put("IdentitiesOnly", if ids_only { "yes" } else { "" });
        put("IdentityAgent", &agent);
        put("ProxyJump", &jump);
        let (search, marks) = self.form_marks(v, editing);
        let m = HostMeta {
            search,
            marks,
            group: v.get("group").trim().chars().take(64).collect(),
            tags: v
                .get("tags")
                .split(',')
                .filter_map(meta::clean_tag)
                .take(meta::MAX_TAGS)
                .collect(),
            env,
            notes: notes
                .chars()
                .filter(|c| *c == '\n' || !c.is_control())
                .collect(),
            last_connected: editing
                .and_then(|a| self.meta.hosts.get(a))
                .and_then(|m| m.last_connected),
        };
        Ok((alias, opts, m))
    }

    /// A host's own marks as the form gives them: a field the form did
    /// not send keeps what is set; "As the group" keeps `auto` or nothing;
    /// "Off" keeps `auto-off` (they did not work once) as it is.
    fn form_marks(&self, v: &FormEvent, editing: Option<&str>) -> (bool, Option<MarkMode>) {
        let cur = editing.and_then(|a| self.meta.hosts.get(a));
        let search = match v.get("search") {
            "true" => true,
            "false" => false,
            _ => cur.is_some_and(|c| c.search),
        };
        let cur_marks = cur.and_then(|c| c.marks);
        let marks = match v.get("marks") {
            "auto" => cur_marks.filter(|m| *m == MarkMode::Auto),
            "on" => Some(MarkMode::On),
            "powershell" => Some(MarkMode::PowerShell),
            "off" if cur_marks == Some(MarkMode::AutoOff) => cur_marks,
            "off" => Some(MarkMode::Off),
            _ => cur_marks,
        };
        (search, marks)
    }

    /// Saves the marks of a submitted form at once, without the review of
    /// `ssh_config` changes: the host's own (when it exists already: a new
    /// host gets them with the change that adds it) and the group
    /// toggles for the group in the form. Returns whether anything
    /// changed.
    fn save_form_marks(&mut self, v: &FormEvent, m: &HostMeta) -> bool {
        let mut changed = false;
        if let Some((orig, _)) = self.editing.clone()
            && self.entry(&orig).is_some()
        {
            let e = self.meta.hosts.entry(orig.clone()).or_default();
            if e.search != m.search || e.marks != m.marks {
                e.search = m.search;
                e.marks = m.marks;
                changed = true;
            }
            if e.is_empty() {
                self.meta.hosts.remove(&orig);
            }
        }
        if let Some(g) = meta::clean_group(v.get("group")) {
            for (id, which) in [
                ("search_group", GroupMark::Search),
                ("marks_group", GroupMark::Marks),
            ] {
                let want = match v.get(id) {
                    "true" => true,
                    "false" => false,
                    _ => continue,
                };
                if has(self.meta.group(&g), which) != want && self.meta.set_group(&g, which, want) {
                    changed = true;
                }
            }
        }
        if changed {
            self.save_meta();
        }
        changed
    }

    /// Whether some `Include` of the native graph names `path` (literally
    /// or by a pattern).
    fn included(&self, path: &str) -> bool {
        let Some(src) = self.native() else {
            return false;
        };
        if src.graph.includes(path) {
            return true;
        }
        let target: Vec<&str> = path.split('/').collect();
        src.graph.files.iter().any(|f| {
            f.doc.lines.iter().any(|l| match &l.kind {
                Kind::Include(args) => args.iter().any(|a| {
                    let p = include::expand(a, &self.paths.base);
                    let p = crate::glob::normalise(&p).unwrap_or(p);
                    let parts: Vec<&str> = p.split('/').collect();
                    parts.len() == target.len()
                        && parts
                            .iter()
                            .zip(&target)
                            .all(|(g, t)| crate::glob::name_matches(g, t))
                }),
                _ => false,
            })
        })
    }

    /// Plans the change for a submitted form.
    pub fn plan_form(
        &mut self,
        v: &FormEvent,
    ) -> Result<Option<Change>, BTreeMap<&'static str, String>> {
        let editing = self.editing.clone();
        let (alias, opts, m) = self.validate_form(v, editing.as_ref().map(|(a, _)| a.as_str()))?;
        let Some(src) = self.native() else {
            return Err([(
                "alias",
                "Your SSH config has not been read yet. Reload the list and try again.".to_owned(),
            )]
            .into());
        };
        let mut files = Vec::new();
        let old_alias = editing.as_ref().map(|(a, _)| a.clone());
        let summary = match &editing {
            Some((orig, _)) => {
                let e = self
                    .entry(orig)
                    .cloned()
                    .ok_or_else(|| BTreeMap::from([("alias", GONE.to_owned())]))?;
                let file = &src.graph.files[e.file];
                if !self.writable(&file.path) {
                    // Metadata only.
                    return Ok(Some(Change {
                        files: Vec::new(),
                        aliases: Vec::new(),
                        meta: Some((orig.clone(), m, None)),
                        summary: format!("Saved the notes of {orig}."),
                    }));
                }
                let mut doc = file.doc.clone();
                let header = Some(e.header);
                for (k, vals) in &opts {
                    let vals: Vec<Vec<String>> = vals.iter().map(|v| vec![v.clone()]).collect();
                    // Leave untouched what the form did not change.
                    let current: Vec<Vec<String>> = e
                        .all(&k.to_ascii_lowercase())
                        .into_iter()
                        .map(<[String]>::to_vec)
                        .collect();
                    let unchanged = if k == "IdentityFile" {
                        current.first().map(|c| c.join(" ")) == vals.first().map(|c| c.join(" "))
                    } else {
                        current
                            .iter()
                            .take(1)
                            .map(|c| c.join(" "))
                            .collect::<Vec<_>>()
                            == vals.iter().map(|c| c.join(" ")).collect::<Vec<_>>()
                    };
                    if unchanged {
                        continue;
                    }
                    let mut vals = vals;
                    if k == "IdentityFile" && current.len() > 1 && !vals.is_empty() {
                        // Keep the further identity files as they are.
                        vals.extend(current[1..].iter().cloned());
                    }
                    doc.set_option(header, k, &vals)
                        .map_err(|er| BTreeMap::from([("alias", format!("{k}: {er}"))]))?;
                }
                if alias != *orig {
                    let pats: Vec<String> = e
                        .patterns
                        .iter()
                        .map(|p| if p == orig { alias.clone() } else { p.clone() })
                        .collect();
                    doc.set_host_patterns(e.header, &pats)
                        .map_err(|er| BTreeMap::from([("alias", er.to_string())]))?;
                }
                let new = doc.write();
                if new != file.bytes {
                    files.push(FileChange {
                        path: file.path.clone(),
                        old: file.bytes.clone(),
                        existed: !file.missing,
                        new,
                        hand_edited: file.path != self.settings.managed_file,
                    });
                }
                format!("Edit {orig}")
            }
            None => {
                let managed = self.settings.managed_file.clone();
                if self.grants.may_write(&managed) != Some(true) {
                    return Err(BTreeMap::from([(
                        "alias",
                        format!(
                            "The SSH manager may not write {}. Choose another managed file in the settings.",
                            ui::show_path(&managed)
                        ),
                    )]));
                }
                let (old, existed) = match src.graph.index_of(&managed) {
                    Some(i) => (
                        src.graph.files[i].bytes.clone(),
                        !src.graph.files[i].missing,
                    ),
                    None => (Vec::new(), false),
                };
                let mut doc = Document::parse(&old)
                    .map_err(|e| BTreeMap::from([("alias", format!("{managed}: {e}"))]))?;
                if doc.lines.is_empty() {
                    doc.insert_line(
                        0,
                        &format!(
                            "# Hosts added with the SSH manager of {}. Edit freely; it keeps your changes.",
                            crabitty_brand::PRODUCT_NAME
                        ),
                    );
                }
                let opts: Vec<(String, Vec<String>)> =
                    opts.into_iter().filter(|(_, v)| !v.is_empty()).collect();
                doc.append_host(std::slice::from_ref(&alias), &opts)
                    .map_err(|er| BTreeMap::from([("alias", er.to_string())]))?;
                files.push(FileChange {
                    path: managed.clone(),
                    old,
                    existed,
                    new: doc.write(),
                    hand_edited: false,
                });
                if !self.included(&managed) {
                    let main = &src.graph.files[0];
                    if self.grants.may_write(&main.path) == Some(false) {
                        return Err(BTreeMap::from([(
                            "alias",
                            format!(
                                "{} is not included from {}, and the SSH manager may not add the Include line. Add the line Include {managed} to {} yourself.",
                                ui::show_path(&managed),
                                ui::show_path(&main.path),
                                ui::show_path(&main.path)
                            ),
                        )]));
                    }
                    let mut mdoc = main.doc.clone();
                    let at = mdoc.top_insert_point();
                    mdoc.insert_line(at, &format!("Include {managed}"));
                    files.push(FileChange {
                        path: main.path.clone(),
                        old: main.bytes.clone(),
                        existed: !main.missing,
                        new: mdoc.write(),
                        hand_edited: true,
                    });
                }
                format!("Add {alias}")
            }
        };
        Ok(Some(Change {
            files,
            aliases: vec![alias.clone()],
            meta: Some((alias, m, old_alias)),
            summary,
        }))
    }

    /// The review text of a change.
    pub fn review_text(&self, c: &Change) -> String {
        let mut s = format!("{}\n\n", c.summary);
        for f in &c.files {
            if f.hand_edited {
                s.push_str(&format!(
                    "{} is your own file. Only the lines below change.\n",
                    ui::show_path(&f.path)
                ));
            }
            if !f.existed {
                s.push_str(&format!("{} will be created.\n", ui::show_path(&f.path)));
            }
        }
        s.push('\n');
        for f in &c.files {
            s.push_str(&crate::diff::unified(&f.path, &f.old, &f.new));
            s.push('\n');
        }
        s.push_str(
            "Apply writes these files. Each file is backed up before its first change, and the settings ssh uses are compared before and after.\n",
        );
        s
    }

    fn show_review(&mut self, h: &mut dyn HostApi, c: Change) -> Result<(), String> {
        let text = self.review_text(&c);
        self.pending = Some(c);
        ui::show_text(
            h,
            panels::DIFF,
            "Review changes",
            &text,
            vec![
                Button::new("apply", "Apply", Tone::Accent),
                Button::new("cancel", "Cancel", Tone::Normal),
            ],
        )
        .map_err(|e| e.to_string())
    }

    /// Saves `hosts.meta`, then the host list of the history search.
    fn save_meta(&mut self) {
        let b = self.meta.to_bytes();
        if let Err(e) = self.store.save(meta::FILE, &b) {
            self.say(format!("Could not save the host notes: {e}"));
        }
        self.publish_hosts();
    }

    // ---- applying ------------------------------------------------------

    fn ssh_g(&mut self, h: &mut dyn HostApi, alias: &str) -> Result<Effective, String> {
        if !self.grants.may_spawn("ssh") {
            return Err(NO_SSH.into());
        }
        let cmd = effective::command(alias, self.paths.ssh_config.as_deref())
            .map_err(|e| e.0.to_owned())?;
        let out = h.run(&cmd).map_err(|e| e.to_string())?;
        if out.code == Some(0) {
            Ok(effective::parse(&out.stdout))
        } else {
            let d = classify::classify(&out.stderr);
            Err(d.report(alias))
        }
    }

    fn evaluation_runs_commands(&self) -> bool {
        self.sources
            .iter()
            .any(|s| s.graph.evaluation_runs_commands())
    }

    /// Applies the pending change. Returns the report shown.
    pub fn apply(&mut self, h: &mut dyn HostApi) -> Result<String, String> {
        let c = self.pending.take().ok_or("There is no change to apply.")?;
        // 1. Every file must be as it was planned against.
        for f in &c.files {
            let current = match h.read(&f.path, crate::config::MAX_BYTES) {
                Ok(b) => Some(b),
                Err(e) if e.is_not_found() => None,
                Err(e) => {
                    return Err(format!(
                        "Could not read {} again ({e}). Nothing was written.",
                        ui::show_path(&f.path)
                    ));
                }
            };
            let same = match &current {
                Some(b) => f.existed && include::digest(b) == include::digest(&f.old),
                None => !f.existed,
            };
            if !same {
                self.refresh(h);
                return Err(format!(
                    "{} changed since it was read. Nothing was written. Review the change again.",
                    ui::show_path(&f.path)
                ));
            }
        }
        // 2. Effective settings before.
        let gate = self.evaluation_runs_commands();
        let mut before = BTreeMap::new();
        if !gate {
            for a in &c.aliases {
                if let Ok(e) = self.ssh_g(h, a) {
                    before.insert(a.clone(), e);
                }
            }
        }
        // 3. Backups before the first write of each user file.
        for f in &c.files {
            if f.existed && !self.meta.backups.contains_key(&f.path) {
                let name = format!(
                    "backups/{}-{}.bak",
                    now_secs(),
                    f.path
                        .chars()
                        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                        .collect::<String>()
                        .trim_matches('_')
                );
                if let Err(e) = self.store.save(&name, &f.old) {
                    return Err(format!(
                        "Could not back up {} ({e}). Nothing was written.",
                        ui::show_path(&f.path)
                    ));
                }
                self.meta.backups.insert(f.path.clone(), name);
                self.save_meta();
            }
        }
        // 4. Write, the managed file first so an Include never points at
        //    a missing file.
        let mut written = Vec::new();
        for f in &c.files {
            // Compare-and-swap in the host: written only if the file is
            // still what the change was planned against.
            let expected = if f.existed {
                sha256_hex(&f.old)
            } else {
                String::new()
            };
            match h.replace_if(&f.path, &f.new, &expected) {
                Ok(true) => {}
                Ok(false) => {
                    self.refresh(h);
                    let mut m = format!(
                        "{} changed since it was read. Nothing more was written. Review the change again.",
                        ui::show_path(&f.path)
                    );
                    if !written.is_empty() {
                        m.push_str(&format!(" Already written: {}.", shown_list(&written)));
                    }
                    return Err(m);
                }
                Err(e) => {
                    let mut m = format!("Could not write {} ({e}).", ui::show_path(&f.path));
                    if !written.is_empty() {
                        m.push_str(&format!(" Already written: {}.", shown_list(&written)));
                    }
                    if e.is_not_found() {
                        m.push_str(" Its directory may not exist yet; create it and try again.");
                    }
                    self.refresh(h);
                    return Err(m);
                }
            }
            written.push(f.path.clone());
        }
        // 5. Metadata.
        if let Some((alias, m, old)) = &c.meta {
            if let Some(old) = old {
                self.meta.rename(old, alias);
            }
            let current = self.meta.hosts.get(alias).cloned().unwrap_or_default();
            let mut m = m.clone();
            m.last_connected = m.last_connected.or(current.last_connected);
            if old.is_some() {
                // An edit: its marks were saved when the form was, and may
                // have changed since (a failed connection); what holds now
                // stays.
                m.search = current.search;
                m.marks = current.marks;
            }
            if m.is_empty() {
                self.meta.hosts.remove(alias);
            } else {
                self.meta.hosts.insert(alias.clone(), m);
            }
            self.save_meta();
        }
        self.refresh(h);
        // 6. Effective settings after.
        let paths: Vec<String> = c.files.iter().map(|f| f.path.clone()).collect();
        let mut report = format!("Saved {}.\n\n", shown_list(&paths));
        if c.files.is_empty() {
            report = format!("{}\n", c.summary);
        } else if gate {
            report.push_str(
                "The settings ssh uses were not compared, because ssh -G would run the Match exec lines of your SSH config. Open Details on the host to run it.\n",
            );
        } else {
            for a in &c.aliases {
                match self.ssh_g(h, a) {
                    Ok(after) => {
                        let b = before.get(a).cloned().unwrap_or_default();
                        report.push_str(&effective::describe(a, &effective::diff(&b, &after)));
                    }
                    Err(why) => {
                        report.push_str(&format!(
                            "ssh -G {a} failed after the change. Use Undo if the change is wrong.\n{why}\n"
                        ));
                    }
                }
            }
        }
        if !c.files.is_empty() {
            self.applied = Some(c);
        }
        Ok(report)
    }

    /// Reverts the last applied change if the files still hold what it
    /// wrote.
    pub fn undo(&mut self, h: &mut dyn HostApi) -> Result<String, String> {
        let c = self.applied.take().ok_or("There is no change to undo.")?;
        let mut rev = Change {
            files: Vec::new(),
            aliases: c.aliases.clone(),
            meta: None,
            summary: format!("Undo {}", lower_first(&c.summary)),
        };
        for f in c.files.iter().rev() {
            rev.files.push(FileChange {
                path: f.path.clone(),
                old: f.new.clone(),
                existed: true,
                new: f.old.clone(),
                hand_edited: f.hand_edited,
            });
        }
        self.pending = Some(rev);
        self.apply(h)
    }

    // ---- checks and host keys -----------------------------------------

    /// Tries a batch-mode connection (`ssh -o BatchMode=yes -o
    /// ConnectTimeout=10 -- <alias> true`; no prompts, nothing accepted)
    /// and classifies a failure.
    pub fn check(&mut self, h: &mut dyn HostApi, alias: &str) -> Result<(), String> {
        crate::alias::validate(alias).map_err(|e| e.0.to_owned())?;
        if !self.grants.may_spawn("ssh") {
            return Err(NO_SSH.into());
        }
        let mut args = Vec::new();
        if let Some(c) = &self.paths.ssh_config {
            args.extend(["-F".to_owned(), c.clone()]);
        }
        args.extend(
            [
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=10",
                "--",
                alias,
                "true",
            ]
            .map(str::to_owned),
        );
        let out = h
            .run(&Command {
                program: "ssh".into(),
                args,
                timeout_ms: 30_000,
                ..Command::default()
            })
            .map_err(|e| e.to_string())?;
        if out.code == Some(0) {
            self.diagnoses.remove(alias);
            let r = ui::show_text(
                h,
                panels::REPORT,
                &format!("{alias} is reachable"),
                &format!("Connected to {alias} and logged in without any prompt.\n"),
                Vec::new(),
            );
            ok_or_log(&mut self.messages, "report", r);
            self.say(format!("{alias} is reachable"));
            return Ok(());
        }
        let d = if out.timed_out {
            classify::classify(b"Connection timed out")
        } else {
            classify::classify(&out.stderr)
        };
        let mut text = d.report(alias);
        let mut buttons = Vec::new();
        if d.id() == "hostkey.changed"
            && let (Some(host), Some((file, line))) = (&d.captures.host, &d.captures.offending)
        {
            match h.read(file, 16 << 20) {
                Ok(b) => match crate::known_hosts::entry_at(&b, *line) {
                    Some(e) => text.push_str(&format!(
                        "Fingerprint recorded at line {line}: {}\n",
                        e.fingerprint()
                    )),
                    None => text.push_str("The recorded line could not be read as a key.\n"),
                },
                Err(e) => text.push_str(&format!(
                    "The recorded key could not be read ({e}). Compare it with ssh-keygen -l -F {host}.\n"
                )),
            }
            text.push_str(&format!(
                "\nIf the server's administrator confirms the new key, remove the old one with the button below, which asks again first. It runs ssh-keygen -R {host} -f {file}. The next connection then asks you to accept the new key.\n"
            ));
            self.prompts
                .retain(|_, i| !matches!(i, Intent::Forget { .. }));
            buttons.push(Button::new("forget", "Remove the old key…", Tone::Error));
            self.forget_target = Some((alias.to_owned(), host.clone(), file.clone()));
        }
        let (title, body) = d.notice(alias);
        let r = ui::notify(h, &title, &body, ui::Urgency::Normal);
        ok_or_log(&mut self.messages, "notify", r);
        let r = ui::show_text(h, panels::REPORT, &title, &text, buttons);
        ok_or_log(&mut self.messages, "report", r);
        self.say(d.notice(alias).0);
        self.last_report = text;
        self.diagnoses.insert(alias.to_owned(), d);
        Ok(())
    }

    fn ask_forget(&mut self, h: &mut dyn HostApi) -> Result<(), String> {
        let (alias, host, file) = self
            .forget_target
            .clone()
            .ok_or("There is no recorded key to remove.")?;
        let fp = self
            .diagnoses
            .get(&alias)
            .and_then(|d| d.captures.new_fingerprint.clone())
            .unwrap_or_default();
        let id = ui::open_prompt(
            h,
            None,
            Prompt::Confirm(ui::ConfirmPrompt {
                title: format!("Remove the recorded key of {host}?"),
                detail: format!(
                    "Do this only after the server's administrator has confirmed the new key {fp}. This runs ssh-keygen -R {host} -f {file}, and ssh keeps the old file as {file}.old."
                ),
                accept_label: "Remove key".into(),
                destructive: true,
            }),
        )
        .map_err(|e| e.to_string())?;
        self.prompts.insert(id, Intent::Forget { host, file });
        Ok(())
    }

    /// Removes a host's recorded keys with `ssh-keygen -R` (after the
    /// user confirmed).
    pub fn forget(
        &mut self,
        h: &mut dyn HostApi,
        host: &str,
        file: &str,
    ) -> Result<String, String> {
        let cmd = keys::remove_known_host_command(host, file)
            .ok_or("This host name cannot be passed to ssh-keygen.")?;
        let out = h.run(&cmd).map_err(|e| e.to_string())?;
        if out.code == Some(0) {
            self.diagnoses
                .retain(|_, d| d.captures.host.as_deref() != Some(host));
            self.forget_target = None;
            Ok(format!(
                "The recorded key of {host} was removed from {file}. The next connection asks you to accept the server's key: compare its fingerprint first.\n"
            ))
        } else {
            Err(format!(
                "ssh-keygen -R failed: {}",
                classify::sanitise(
                    String::from_utf8_lossy(&out.stderr)
                        .lines()
                        .next()
                        .unwrap_or("")
                )
            ))
        }
    }

    // ---- effective settings, agent, keys ------------------------------

    /// What the plugin knows about a host without running anything: where
    /// it is defined and the user's own notes.
    pub fn host_details(&self, alias: &str) -> String {
        let mut s = String::new();
        if let Some(e) = self.entry(alias) {
            let path = &self.sources[0].graph.files[e.file].path;
            s.push_str(&format!(
                "Defined in {}, line {}.\n",
                ui::show_path(path),
                e.header + 1
            ));
            if e.conditional {
                s.push_str(
                    "It applies only when the Host or Match block around its Include matches.\n",
                );
            }
        }
        if let Some(m) = self.meta.hosts.get(alias) {
            if !m.group.is_empty() {
                s.push_str(&format!("Group: {}\n", m.group));
            }
            if !m.env.is_empty() {
                s.push_str(&format!("Environment: {}\n", m.env));
            }
            if !m.tags.is_empty() {
                s.push_str(&format!("Tags: {}\n", m.tags.join(", ")));
            }
            if let Some(t) = m.last_connected {
                s.push_str(&format!(
                    "Last used {}.\n",
                    format_age(now_secs().saturating_sub(t))
                ));
            }
            if !m.notes.is_empty() {
                s.push_str(&format!("\nNotes:\n{}\n", m.notes));
            }
        }
        s
    }

    /// The details view of a host; with `run`, also the settings ssh uses
    /// for it (`ssh -G`).
    fn show_effective(
        &mut self,
        h: &mut dyn HostApi,
        alias: &str,
        run: bool,
    ) -> Result<(), String> {
        let mut text = self.host_details(alias);
        text.push('\n');
        if run {
            match self.ssh_g(h, alias) {
                Ok(e) => {
                    text.push_str(&format!(
                        "Settings ssh uses for this host (ssh -G {alias}):\n\n"
                    ));
                    for (k, vs) in &e {
                        for v in vs {
                            text.push_str(&format!("{k} {v}\n"));
                        }
                    }
                }
                Err(why) => text.push_str(&why),
            }
        } else {
            text.push_str("The settings ssh uses were not computed, because ssh -G would run the Match exec lines of your SSH config.\n");
        }
        ui::show_text(
            h,
            panels::REPORT,
            &ui::clip(alias, limits::TITLE),
            &text,
            Vec::new(),
        )
        .map_err(|e| e.to_string())
    }

    fn effective_or_ask(&mut self, h: &mut dyn HostApi, alias: &str) -> Result<(), String> {
        if self.evaluation_runs_commands() {
            let id = ui::open_prompt(
                h,
                None,
                Prompt::Confirm(ui::ConfirmPrompt {
                    title: "Run the Match exec commands?".into(),
                    detail: "Your SSH config has Match exec lines. To show the settings ssh uses for this host, ssh -G runs those commands.".into(),
                    accept_label: "Run ssh -G".into(),
                    destructive: false,
                }),
            )
            .map_err(|e| e.to_string())?;
            self.prompts.insert(id, Intent::Effective(alias.to_owned()));
            Ok(())
        } else {
            self.show_effective(h, alias, true)
        }
    }

    /// Lists the agent's keys (`ssh-add -l`; the host gives the program the
    /// agent only with `agent.sock`).
    pub fn show_agent(&mut self, h: &mut dyn HostApi) -> Result<(), String> {
        if !self.grants.may_spawn("ssh-add") {
            return Err("The SSH manager is not allowed to run ssh-add.".into());
        }
        let out = h
            .run(&keys::list_agent_command())
            .map_err(|e| e.to_string())?;
        let text = match keys::agent_state(out.code, &out.stdout, &out.stderr) {
            keys::AgentState::Keys(ids) => {
                let mut s = if ids.len() == 1 {
                    "1 key in the agent:\n\n".to_owned()
                } else {
                    format!("{} keys in the agent:\n\n", ids.len())
                };
                for i in ids {
                    s.push_str(&format!(
                        "{} {} {} ({})\n",
                        i.bits, i.fingerprint, i.comment, i.key_type
                    ));
                }
                s
            }
            keys::AgentState::Empty => "The agent holds no keys.\n".into(),
            keys::AgentState::NoAgent => {
                if self.grants.has("agent.sock") {
                    "No agent is running, or it does not answer.\n".into()
                } else {
                    "The SSH manager is not allowed to use the agent.\n".into()
                }
            }
            keys::AgentState::Error(e) => format!("ssh-add failed: {e}\n"),
        };
        self.last_report = text.clone();
        ui::show_text(h, panels::REPORT, "Agent keys", &text, Vec::new()).map_err(|e| e.to_string())
    }

    fn show_key_form(
        &mut self,
        h: &mut dyn HostApi,
        errors: Option<(&FormEvent, BTreeMap<&str, String>)>,
    ) -> Result<(), String> {
        let (vals, errs) = match errors {
            Some((v, e)) => (Some(v), e),
            None => (None, BTreeMap::new()),
        };
        let val = |k: &str, d: &str| vals.map_or_else(|| d.to_owned(), |v| v.get(k).to_owned());
        let can_ask = self.askpass == AskpassSeam::Available;
        let f =
            |id: &str, label: &str, help: Option<String>, kind: FieldKind, value: String| Field {
                id: id.into(),
                label: label.into(),
                help,
                kind,
                value: ui::clip(&value, limits::VALUE),
                error: errs.get(id).cloned(),
            };
        let fields = vec![
            f(
                "type",
                "Type",
                Some("FIDO types need a security key and a recent OpenSSH.".into()),
                FieldKind::Choice(vec![
                    ("ed25519".into(), "Ed25519 (recommended)".into()),
                    (
                        "ed25519-sk".into(),
                        "Ed25519 on a security key (FIDO2)".into(),
                    ),
                    ("ecdsa-sk".into(), "ECDSA on a security key (FIDO2)".into()),
                ]),
                val("type", "ed25519"),
            ),
            f(
                "name",
                "Name",
                Some("The key is saved as ~/.ssh/id_<type>_<name>.".into()),
                FieldKind::Text(false),
                val("name", ""),
            ),
            f(
                "comment",
                "Comment",
                None,
                FieldKind::Text(false),
                val("comment", ""),
            ),
            f(
                "passphrase",
                "Protect with a passphrase",
                Some(if can_ask {
                    "A dialog asks for it. It goes straight to ssh-keygen and is never stored."
                        .into()
                } else {
                    "Not available in this version. To protect a key with a passphrase, run ssh-keygen in a terminal.".into()
                }),
                FieldKind::Toggle,
                val("passphrase", if can_ask { "true" } else { "false" }),
            ),
            f(
                "resident",
                "Store the key on the security key (FIDO)",
                None,
                FieldKind::Toggle,
                val("resident", "false"),
            ),
            f(
                "verify",
                "Require the security key's PIN (FIDO)",
                None,
                FieldKind::Toggle,
                val("verify", "false"),
            ),
        ];
        ui::show_form(
            h,
            panels::KEY,
            "New SSH key",
            fields,
            vec![
                Button::new("generate", "Generate", Tone::Accent),
                Button::new("cancel", "Cancel", Tone::Normal),
            ],
        )
        .map_err(|e| e.to_string())
    }

    /// Generates a key from the key form. Returns the report.
    pub fn generate_key(
        &mut self,
        h: &mut dyn HostApi,
        v: &FormEvent,
    ) -> Result<String, BTreeMap<&'static str, String>> {
        let one = |k: &'static str, m: String| BTreeMap::from([(k, m)]);
        let kind =
            KeyType::parse(v.get("type")).ok_or_else(|| one("type", "Choose a type.".into()))?;
        let spec = KeySpec {
            kind,
            name: v.get("name").trim().to_owned(),
            comment: v.get("comment").trim().to_owned(),
            passphrase: v.get("passphrase") == "true",
            resident: v.get("resident") == "true",
            verify_required: v.get("verify") == "true",
        };
        if !self.grants.may_spawn("ssh-keygen") {
            return Err(one(
                "name",
                "The SSH manager is not allowed to run ssh-keygen.".into(),
            ));
        }
        if spec.kind.is_sk() && self.version.is_none() {
            let out = h.run(&keys::version_command()).ok();
            self.version = out.and_then(|o| Version::parse(&String::from_utf8_lossy(&o.stderr)));
        }
        let cmd = keys::generate_command(&spec, self.askpass, self.version).map_err(|e| {
            let field = match e {
                keys::KeyError::NoAskpass => "passphrase",
                keys::KeyError::TooOld(_) => "type",
                keys::KeyError::Invalid(_) => "name",
            };
            one(field, e.to_string())
        })?;
        let tilde = spec.path();
        if self.grants.may_write(&tilde) == Some(false) {
            return Err(one(
                "name",
                format!("The SSH manager may not create {tilde}. Choose another name."),
            ));
        }
        // Existence: fs.stat needs a read grant, which private keys never
        // get; when it is denied, ssh-keygen itself refuses to overwrite
        // (it asks on standard input, which is empty, and exits).
        if h.stat(&tilde).is_ok() {
            return Err(one(
                "name",
                format!("{tilde} already exists. Choose another name."),
            ));
        }
        // The broker expands a leading `~/` in the path arguments it
        // checked (plugins spec 8.6), so `-f ~/.ssh/...` reaches ssh-keygen
        // as an absolute path.
        let out = h.run(&cmd).map_err(|e| one("name", e.to_string()))?;
        if out.code != Some(0) {
            if String::from_utf8_lossy(&out.stderr).contains("already exists") {
                return Err(one(
                    "name",
                    format!("{tilde} already exists. Choose another name."),
                ));
            }
            let d = classify::classify(&out.stderr);
            let first = classify::sanitise(
                String::from_utf8_lossy(&out.stderr)
                    .lines()
                    .next()
                    .unwrap_or(""),
            );
            return Err(one(
                "name",
                format!(
                    "ssh-keygen failed: {}",
                    d.rule.map_or(first, |r| r.title.to_owned())
                ),
            ));
        }
        let fp = h
            .run(&keys::fingerprint_command(&format!("{tilde}.pub")))
            .ok()
            .map(|o| keys::parse_identities(&o.stdout))
            .and_then(|v| v.into_iter().next());
        let mut s = format!("Created {tilde} and {tilde}.pub.\n");
        if let Some(i) = fp {
            s.push_str(&format!(
                "Fingerprint: {} ({})\n",
                i.fingerprint, i.key_type
            ));
        }
        s.push_str(&format!(
            "To use it for a host, enter {tilde} as the host's identity file.\n"
        ));
        Ok(s)
    }

    // ---- UI events -----------------------------------------------------

    /// `guest.on-ui`.
    pub fn on_ui(&mut self, h: &mut dyn HostApi, ev: UiEvent) -> Result<(), String> {
        match ev {
            UiEvent::Row(r) if r.panel == panels::HOSTS => {
                if r.row.starts_with('!') {
                    if let Some(i) = r
                        .row
                        .strip_prefix("!problem:")
                        .and_then(|i| i.parse::<usize>().ok())
                        && let Some(p) = self.problems().get(i).cloned()
                    {
                        return ui::show_text(h, panels::REPORT, NEEDS_ATTENTION, &p, Vec::new())
                            .map_err(|e| e.to_string());
                    }
                    return Ok(());
                }
                let (si, alias) = self.parse_row_id(&r.row).ok_or(GONE)?;
                let alias = alias.to_owned();
                let native = si == 0;
                match r.action.as_str() {
                    "" | "connect" => self.connect(h, &r.row, Placement::NewTab, None),
                    "split" => self.connect(h, &r.row, Placement::SplitRight, None),
                    "edit" if native => self.show_form(h, Some(&alias), None),
                    "duplicate" if native => self.show_form(h, None, Some(&alias)),
                    "delete" if native => self.ask_delete(h, &alias),
                    "check" if native => self.check(h, &alias),
                    "effective" if native => self.effective_or_ask(h, &alias),
                    "attach" if native => self.attach_sessions(h, &alias, None),
                    _ => Err("This action is not available for hosts in WSL.".into()),
                }
            }
            UiEvent::Button(p, b) if p == panels::HOSTS => match b.as_str() {
                "add" => self.show_form(h, None, None),
                "reload" => {
                    self.refresh(h);
                    self.show_hosts(h)
                }
                "filter" => {
                    let id = ui::open_prompt(
                        h,
                        None,
                        Prompt::Text(ui::TextPrompt {
                            label: "Show hosts whose name, address, group or tag contains".into(),
                            initial: self.filter.clone(),
                            secret: false,
                        }),
                    )
                    .map_err(|e| e.to_string())?;
                    self.prompts.insert(id, Intent::Filter);
                    Ok(())
                }
                "agent" => self.show_agent(h),
                "key" => self.show_key_form(h, None),
                _ => Ok(()),
            },
            UiEvent::Submitted(f) if f.panel == panels::EDIT => {
                if f.button != "save" {
                    return ui::close_panel(h, panels::EDIT).map_err(|e| e.to_string());
                }
                let planned = self.plan_form(&f);
                // The marks are saved at once, whatever else waits for
                // review.
                let marks_changed = match &planned {
                    Ok(Some(c)) => match &c.meta {
                        Some((_, m, _)) => self.save_form_marks(&f, m),
                        None => false,
                    },
                    _ => false,
                };
                match planned {
                    Ok(Some(c)) if c.files.is_empty() => {
                        if let Some((alias, m, _)) = c.meta.clone() {
                            if m.is_empty() {
                                self.meta.hosts.remove(&alias);
                            } else {
                                self.meta.hosts.insert(alias, m);
                            }
                            self.save_meta();
                        }
                        let r = ui::close_panel(h, panels::EDIT);
                        ok_or_log(&mut self.messages, "close", r);
                        self.publish(h);
                        self.show_hosts(h)
                    }
                    Ok(Some(c)) => {
                        if marks_changed {
                            self.publish(h);
                        }
                        let r = ui::close_panel(h, panels::EDIT);
                        ok_or_log(&mut self.messages, "close", r);
                        self.show_review(h, c)
                    }
                    Ok(None) => Ok(()),
                    Err(errors) => {
                        let entry = self
                            .editing
                            .as_ref()
                            .and_then(|(a, _)| self.entry(a))
                            .cloned();
                        let fields = self.form_fields(entry.as_ref(), None, Some(&f), &errors);
                        ui::show_form(
                            h,
                            panels::EDIT,
                            "Fix the marked fields",
                            fields,
                            vec![
                                Button::new("save", "Review and save", Tone::Accent),
                                Button::new("cancel", "Cancel", Tone::Normal),
                            ],
                        )
                        .map_err(|e| e.to_string())
                    }
                }
            }
            UiEvent::Button(p, b) if p == panels::EDIT || p == panels::KEY => {
                let _ = b;
                ui::close_panel(h, &p).map_err(|e| e.to_string())
            }
            UiEvent::Button(p, b) if p == panels::DIFF => match b.as_str() {
                "apply" => {
                    let (title, text, buttons) = match self.apply(h) {
                        Ok(r) => ("Saved", r, vec![Button::new("undo", "Undo", Tone::Normal)]),
                        Err(e) => ("Not saved", e, Vec::new()),
                    };
                    self.last_report = text.clone();
                    let r = ui::show_text(h, panels::DIFF, title, &text, buttons);
                    ok_or_log(&mut self.messages, "report", r);
                    if self.applied.is_some() {
                        let r = self.show_hosts(h);
                        if let Err(e) = r {
                            self.say(e);
                        }
                    }
                    Ok(())
                }
                "undo" => {
                    let (title, text) = match self.undo(h) {
                        Ok(r) => ("Undone", r),
                        Err(e) => ("Not undone", e),
                    };
                    self.last_report = text.clone();
                    ui::show_text(h, panels::DIFF, title, &text, Vec::new())
                        .map_err(|e| e.to_string())
                }
                _ => {
                    self.pending = None;
                    ui::close_panel(h, panels::DIFF).map_err(|e| e.to_string())
                }
            },
            UiEvent::Submitted(f) if f.panel == panels::KEY => {
                if f.button != "generate" {
                    return ui::close_panel(h, panels::KEY).map_err(|e| e.to_string());
                }
                match self.generate_key(h, &f) {
                    Ok(report) => {
                        self.last_report = report.clone();
                        let r = ui::close_panel(h, panels::KEY);
                        ok_or_log(&mut self.messages, "close", r);
                        ui::show_text(h, panels::REPORT, "New SSH key", &report, Vec::new())
                            .map_err(|e| e.to_string())
                    }
                    Err(errs) => self.show_key_form(h, Some((&f, errs))),
                }
            }
            UiEvent::Button(p, b) if p == panels::REPORT && b == "forget" => self.ask_forget(h),
            UiEvent::Confirmed(id, yes) => {
                let Some(intent) = self.prompts.remove(&id) else {
                    return Ok(());
                };
                if !yes {
                    return match intent {
                        // Declining to run ssh -G still shows what is known,
                        Intent::Effective(alias) => self.show_effective(h, &alias, false),
                        // and still connects, without command marks.
                        Intent::ConnectMarks(row, p, w) => {
                            self.connect_answered(h, &row, p, w, false)
                        }
                        _ => Ok(()),
                    };
                }
                match intent {
                    Intent::Delete(alias) => {
                        let c = self.plan_delete(&alias)?;
                        self.show_review(h, c)
                    }
                    Intent::Forget { host, file } => {
                        let (title, text) = match self.forget(h, &host, &file) {
                            Ok(t) => ("Key removed", t),
                            Err(e) => ("Key not removed", e),
                        };
                        self.last_report = text.clone();
                        ui::show_text(h, panels::REPORT, title, &text, Vec::new())
                            .map_err(|e| e.to_string())
                    }
                    Intent::Effective(alias) => self.show_effective(h, &alias, true),
                    Intent::ConnectMarks(row, p, w) => self.connect_answered(h, &row, p, w, true),
                    Intent::GroupOff(which, g) => self.set_group_mark(h, which, &g, false),
                    _ => Ok(()),
                }
            }
            UiEvent::Picked(id, row) => match self.prompts.remove(&id) {
                Some(Intent::ConnectPick(p, w)) => self.connect(h, &row, p, w),
                Some(Intent::GroupPick(which, w)) => {
                    self.group_action(h, which, Some(row.as_str()), w)
                }
                Some(Intent::AttachHostPick(w)) => self.attach_sessions(h, &row, w),
                Some(Intent::AttachPick(alias, w)) => self.open_session(h, &alias, &row, w),
                _ => Ok(()),
            },
            UiEvent::Text(id, text) => match self.prompts.remove(&id) {
                Some(Intent::Filter) => {
                    self.filter = ui::clip(&text, 128);
                    self.show_hosts(h)
                }
                _ => Ok(()),
            },
            UiEvent::Cancelled(id) => {
                self.prompts.remove(&id);
                Ok(())
            }
            UiEvent::PanelClosed(p) => {
                if p == panels::DIFF {
                    self.pending = None;
                }
                if p == panels::EDIT {
                    self.editing = None;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn ask_delete(&mut self, h: &mut dyn HostApi, alias: &str) -> Result<(), String> {
        let e = self.entry(alias).cloned().ok_or(GONE)?;
        let path = self.sources[0].graph.files[e.file].path.clone();
        if !self.writable(&path) {
            return Err(format!(
                "{alias} is defined in {}, which the SSH manager may not change.",
                ui::show_path(&path)
            ));
        }
        let id = ui::open_prompt(
            h,
            None,
            Prompt::Confirm(ui::ConfirmPrompt {
                title: format!("Delete {alias}?"),
                detail: format!(
                    "Its lines in {} are removed after you review the change.",
                    ui::show_path(&path)
                ),
                accept_label: "Review deletion".into(),
                destructive: true,
            }),
        )
        .map_err(|e| e.to_string())?;
        self.prompts.insert(id, Intent::Delete(alias.to_owned()));
        Ok(())
    }

    /// Plans removing `alias` (its whole block, or just its pattern when the
    /// `Host` line names others too).
    pub fn plan_delete(&self, alias: &str) -> Result<Change, String> {
        let e = self.entry(alias).cloned().ok_or(GONE)?;
        let file = &self.sources[0].graph.files[e.file];
        let mut doc = file.doc.clone();
        if e.patterns.len() > 1 {
            let rest: Vec<String> = e
                .patterns
                .iter()
                .filter(|p| **p != alias)
                .cloned()
                .collect();
            doc.set_host_patterns(e.header, &rest)
                .map_err(|x| x.to_string())?;
        } else {
            doc.remove_block(e.header).map_err(|x| x.to_string())?;
        }
        Ok(Change {
            files: vec![FileChange {
                path: file.path.clone(),
                old: file.bytes.clone(),
                existed: !file.missing,
                new: doc.write(),
                hand_edited: file.path != self.settings.managed_file,
            }],
            aliases: Vec::new(),
            meta: None,
            summary: format!("Delete {alias}"),
        })
    }
}

/// The error when a host the user acted on is no longer in the config.
const GONE: &str = "This host is no longer in your SSH config. Reload the list.";
/// The error when the plugin may not run ssh.
const NO_SSH: &str = "The SSH manager is not allowed to run ssh.";

/// Paths for a sentence: home folder as `~`, joined by commas and "and".
fn shown_list(paths: &[String]) -> String {
    let shown: Vec<String> = paths.iter().map(|p| ui::show_path(p)).collect();
    match shown.split_last() {
        None => String::new(),
        Some((last, [])) => last.clone(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
    }
}

/// The group heading of rows that need attention.
pub const NEEDS_ATTENTION: &str = "Needs attention";

/// Something in the configuration that needs the user's attention.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attention {
    /// What it is about: the host's alias, or the file or pattern.
    pub title: String,
    /// What is wrong and what to do about it.
    pub detail: String,
}

/// The status item's text and tooltip for `hosts` hosts and `problems`
/// things that need attention.
pub fn status_text(hosts: usize, problems: usize) -> (String, String) {
    let noun = if hosts == 1 { "host" } else { "hosts" };
    let mut tooltip = format!("{hosts} {noun} in your SSH config");
    if problems > 0 {
        let verb = if problems == 1 { "needs" } else { "need" };
        tooltip.push_str(&format!(
            ". {problems} {verb} attention. Click to open the list."
        ));
    }
    (format!("SSH {hosts}"), tooltip)
}

/// Where a host connects as a person reads it: `user@host`, and the port
/// only when it is not 22.
pub fn address(e: &HostEntry) -> String {
    let host = e.get("hostname").unwrap_or(&e.alias);
    let user = e.get("user").map(|u| format!("{u}@")).unwrap_or_default();
    match e.get("port") {
        Some(p) if p != "22" => format!("{user}{host}, port {p}"),
        _ => format!("{user}{host}"),
    }
}

/// The aliases a `Host` block names, for the line `line` of `doc` (the
/// nearest block start above it); `None` outside a `Host` block.
fn block_name(doc: &Document, line: usize) -> Option<String> {
    let start = doc
        .lines
        .get(..=line)?
        .iter()
        .rev()
        .find(|l| l.kind.is_header())?;
    let Kind::Host(patterns) = &start.kind else {
        return None;
    };
    let concrete: Vec<&str> = patterns
        .iter()
        .filter(|p| hosts::is_concrete(p))
        .map(String::as_str)
        .collect();
    Some(if concrete.is_empty() {
        format!("Host {}", patterns.join(" "))
    } else {
        concrete.join(", ")
    })
}

fn lower_first(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_lowercase().chain(c).collect(),
        None => String::new(),
    }
}

/// How long ago, in words.
pub fn format_age(secs: u64) -> String {
    let n = |v: u64, one: &str, many: &str| {
        if v == 1 {
            format!("1 {one} ago")
        } else {
            format!("{v} {many} ago")
        }
    };
    match secs {
        0..=89 => "just now".into(),
        90..=5399 => n(secs / 60, "minute", "minutes"),
        5400..=129_599 => n(secs / 3600, "hour", "hours"),
        _ => n(secs / 86_400, "day", "days"),
    }
}

/// What the problems of a graph say, for tests and logs.
pub fn describe_problems(p: &[Problem]) -> Vec<String> {
    p.iter().map(Problem::describe).collect()
}

/// Lower-case hex SHA-256 (the `fs.replace-if` expectation).
fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
