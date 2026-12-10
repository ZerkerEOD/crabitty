//! The host side of the interfaces of plugin API 1.6 (`shares`,
//! `channels4`, `terminal3`, `profiles2`, and the exports `capture2-guest`
//! and `terminal3-guest`). Every call checks its grant or declaration
//! first and the shape of its arguments, as those of API 1.3 do
//! ([`crate::calls_1_3`]):
//!
//! - `shares.read` reads a file another plugin published: both plugins
//!   come with the terminal, both declare the share, the publisher is
//!   switched on; the file is read with the confinement of
//!   [`crate::storage`] (no links, no reparse points, a regular file) and
//!   at most [`rh::MAX_SHARE_BYTES`].
//! - `channels4.open-host-quiet` opens a channel to a host as
//!   `channels3.open-host` does, with `RemoteRequest::OpenHostChannel`'s
//!   `quiet` set; `channels4.close-kind` gives why one closed, as a kind,
//!   once.
//! - `terminal3.open-ssh` checks `pane.open:ssh` (and `pane.open:wsl`), the
//!   alias and the texts, builds a [`RemoteLaunch`] and asks the window
//!   with `PluginRequest::OpenSsh`; command marks only for plugins that
//!   come with the terminal.
//! - `profiles2.set-profiles` is `profiles.set-profiles` with ssh facts:
//!   the host builds the plain argv and keeps the facts in the index.
//!
//! The same answers reach components (through the `Host` traits) and
//! service plugins (through [`dispatch`]). The exports are delivered by
//! the workers ([`deliver`], from `guest_ext::deliver_ext`).

use std::collections::{BTreeMap, VecDeque};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crabitty_core::layout::WindowId;
use crabitty_core::plugins::{PaneVia as CoreVia, PluginRequest, ReachKind as CoreKind};
use crabitty_core::remote_launch::{RemoteEnv, RemoteLaunch, RemoteMarks, valid_distro};
use crabitty_plugin_api::index::{CachedMarks, CachedSsh};
use crabitty_plugin_api::manifest::{HostKind, share_name_ok};
use crabitty_plugin_api::{Manifest, PluginId, TrustLevel};
use crabitty_plugin_rpc::call::Response;
use crabitty_plugin_rpc::hosts as rh;
use crabitty_plugin_rpc::value::{Bytes, Value};

use crate::activation::Failure;
use crate::bindings::plugin::crabitty::plugin::{
    channels4, profiles, profiles2, terminal, terminal3, types,
};
use crate::bindings::plugin::exports::crabitty::plugin::capture2_guest as k2;
use crate::caps::Check;
use crate::ctx::{OPEN_WAIT, PluginCtx};
use crate::env::{HostEnv, PluginShared, lock};
use crate::worker::Guest;

type Error = types::Error;
type R<T> = Result<T, Error>;

/// What `shares.read` answers a plugin that does not come with the
/// terminal.
pub const SHARES_BUNDLED_ONLY: &str = "shares: only between plugins that come with the terminal";

/// What `shares.read` answers when the publisher is not installed or is
/// switched off (inside `error.unsupported`).
pub const SHARE_UNAVAILABLE: &str = "unavailable";

/// Close kinds kept for one instance at most (the oldest goes first).
pub const MAX_CLOSE_KINDS: usize = 16;
/// `pane-via` records waiting for one instance at most (the oldest goes
/// first; a newer one of the same pane replaces it).
pub const MAX_WAITING_VIAS: usize = 4096;
/// Panes whose connection the host thread keeps at most.
pub const MAX_KEPT_VIAS: usize = 4096;
/// `ssh-marks-failed` events waiting for one instance at most.
pub const MAX_MARKS_FAILED: usize = 64;
/// Longest alias told in `ssh-marks-failed`, in characters.
pub const MAX_FAILED_ALIAS: usize = 255;

/// What the host thread tells a worker about a share's publisher.
#[derive(Clone, Debug)]
pub struct Publisher {
    /// Its trust level.
    pub trust: TrustLevel,
    /// Its manifest.
    pub manifest: Arc<Manifest>,
    /// It is switched on (and not refused for this host by anything but
    /// running in the other one).
    pub enabled: bool,
}

/// The API 1.6 state of one instance.
#[derive(Debug, Default)]
pub struct Ext6 {
    close_kinds: Mutex<VecDeque<(u64, rh::ReachKind)>>,
    vias: Mutex<VecDeque<rh::PaneVia>>,
    marks_failed: Mutex<VecDeque<(u64, String)>>,
    /// The plugin does not export `capture2-guest` (stop queueing).
    pub no_via_export: AtomicBool,
    /// The plugin does not export `terminal3-guest` (stop queueing).
    pub no_ssh_export: AtomicBool,
}

impl Ext6 {
    /// Keeps why channel `chan` closed for `channels4.close-kind`.
    pub fn keep_close_kind(&self, chan: u64, kind: CoreKind) {
        let Some(kind) = rh::ReachKind::parse(kind.as_str()) else {
            return;
        };
        let mut d = lock(&self.close_kinds);
        d.retain(|(c, _)| *c != chan);
        if d.len() >= MAX_CLOSE_KINDS {
            d.pop_front();
        }
        d.push_back((chan, kind));
    }

    /// The kind kept for `chan`, forgotten as it is given.
    pub fn take_close_kind(&self, chan: u64) -> Option<rh::ReachKind> {
        let mut d = lock(&self.close_kinds);
        let i = d.iter().position(|(c, _)| *c == chan)?;
        d.remove(i).map(|(_, k)| k)
    }

    /// Queues a pane's connection for `on-pane-via`.
    pub fn push_via(&self, v: rh::PaneVia) {
        if self.no_via_export.load(Ordering::Acquire) {
            return;
        }
        let mut q = lock(&self.vias);
        q.retain(|x| x.pane != v.pane);
        if q.len() >= MAX_WAITING_VIAS {
            q.pop_front();
        }
        q.push_back(v);
    }

    /// Queues an `on-ssh-marks-failed` (the alias cleaned and bounded).
    pub fn push_marks_failed(&self, pane: u64, alias: &str) {
        if self.no_ssh_export.load(Ordering::Acquire) {
            return;
        }
        let mut q = lock(&self.marks_failed);
        if q.len() >= MAX_MARKS_FAILED {
            q.pop_front();
        }
        q.push_back((pane, crate::sanitize::line(alias, MAX_FAILED_ALIAS)));
    }

    /// The oldest `ssh-marks-failed` waiting.
    fn pop_marks_failed(&self) -> Option<(u64, String)> {
        lock(&self.marks_failed).pop_front()
    }

    /// Whether events wait.
    pub fn waiting(&self) -> bool {
        !lock(&self.vias).is_empty() || !lock(&self.marks_failed).is_empty()
    }
}

/// What the host thread knows about the connection of each ssh pane, until
/// it closes (at most [`MAX_KEPT_VIAS`]; beyond, the pane with the lowest
/// id goes).
#[derive(Debug, Default)]
pub struct Vias {
    by_pane: BTreeMap<u64, rh::PaneVia>,
}

impl Vias {
    /// Keeps `v` (a newer one of the same pane replaces the older).
    pub fn keep(&mut self, v: rh::PaneVia) {
        if !self.by_pane.contains_key(&v.pane)
            && self.by_pane.len() >= MAX_KEPT_VIAS
            && let Some(first) = self.by_pane.keys().next().copied()
        {
            self.by_pane.remove(&first);
        }
        self.by_pane.insert(v.pane, v);
    }

    /// The pane closed.
    pub fn forget(&mut self, pane: u64) {
        self.by_pane.remove(&pane);
    }

    /// Every connection known, by pane.
    pub fn all(&self) -> Vec<rh::PaneVia> {
        self.by_pane.values().cloned().collect()
    }

    /// Nothing is known.
    pub fn is_empty(&self) -> bool {
        self.by_pane.is_empty()
    }
}

/// A pane's connection on the wire of `capture2-guest`.
pub fn rpc_via(run: &str, v: &CoreVia) -> rh::PaneVia {
    let l = &v.launch;
    rh::PaneVia {
        run: run.to_owned(),
        pane: v.pane.0,
        alias: l.alias.clone(),
        env: l.env_text(),
        target: l.target.clone(),
        jump: l.jump.clone(),
        group: l.group.clone(),
        marks: v.marks.as_str().to_owned(),
        source: l.source.clone(),
    }
}

/// [`rh::PaneVia`] for a component.
pub fn guest_via(v: &rh::PaneVia) -> k2::PaneVia {
    k2::PaneVia {
        run: v.run.clone(),
        pane: v.pane,
        alias: v.alias.clone(),
        env: v.env.clone(),
        target: v.target.clone(),
        jump: v.jump.clone(),
        group: v.group.clone(),
        marks: v.marks.clone(),
        source: v.source.clone(),
    }
}

/// The index's ssh facts of a profile as the connection the window opens
/// (`None` when they no longer pass the checks).
pub fn launch_of_cached(x: &CachedSsh, source: &str) -> Option<RemoteLaunch> {
    let env = match &x.wsl_distro {
        Some(d) => RemoteEnv::Wsl { distro: d.clone() },
        None => RemoteEnv::Native,
    };
    let marks = match x.marks {
        CachedMarks::Plain => RemoteMarks::Plain,
        CachedMarks::Posix => RemoteMarks::Posix,
        CachedMarks::PowerShell => RemoteMarks::PowerShell,
    };
    RemoteLaunch::new(
        &x.alias,
        env,
        marks,
        x.target.as_deref(),
        x.jump.as_deref(),
        x.group.as_deref(),
        source,
    )
    .ok()
}

/// The index's form of a checked connection.
pub fn cached_of(l: &RemoteLaunch) -> CachedSsh {
    CachedSsh {
        alias: l.alias.clone(),
        wsl_distro: match &l.env {
            RemoteEnv::Native => None,
            RemoteEnv::Wsl { distro } => Some(distro.clone()),
        },
        marks: match l.marks {
            RemoteMarks::Plain => CachedMarks::Plain,
            RemoteMarks::Posix => CachedMarks::Posix,
            RemoteMarks::PowerShell => CachedMarks::PowerShell,
        },
        target: l.target.clone(),
        jump: l.jump.clone(),
        group: l.group.clone(),
    }
}

fn is_link(md: &std::fs::Metadata) -> bool {
    if md.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

/// A folder on the way to a share: `gone` when it does not exist yet,
/// `invalid` when it is a link or not a folder.
fn share_folder(p: &Path) -> R<()> {
    match std::fs::symlink_metadata(p) {
        Ok(md) if is_link(&md) => Err(Error::Invalid(
            "shares: a link on the way is not followed".into(),
        )),
        Ok(md) if !md.is_dir() => Err(Error::Invalid("shares: not a folder on the way".into())),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(Error::Gone),
        Err(e) => Err(Error::Other(format!("shares: {e}"))),
    }
}

/// Reads `<root>/shared/<name>` with the confinement of
/// [`crate::storage`]: the data folder and `shared` are folders and not
/// links, the file is a regular file and not a link, at most
/// [`rh::MAX_SHARE_BYTES`] (checked before and while it is read). `gone`
/// when any of them does not exist.
pub fn read_share_file(root: &Path, name: &str) -> R<Vec<u8>> {
    if !share_name_ok(name) {
        return Err(Error::Invalid("name: 1 to 32 of a-z, 0-9 and '-'".into()));
    }
    share_folder(root)?;
    let shared = root.join("shared");
    share_folder(&shared)?;
    let path = shared.join(name);
    let md = match std::fs::symlink_metadata(&path) {
        Ok(md) => md,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(Error::Gone),
        Err(e) => return Err(Error::Other(format!("shares: {e}"))),
    };
    if is_link(&md) {
        return Err(Error::Invalid("shares: a link is not followed".into()));
    }
    if !md.is_file() {
        return Err(Error::Invalid("shares: not a file".into()));
    }
    if md.len() > rh::MAX_SHARE_BYTES as u64 {
        return Err(Error::Invalid("shares: the file is over 256 KiB".into()));
    }
    let f = match std::fs::File::open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(Error::Gone),
        Err(e) => return Err(Error::Other(format!("shares: {e}"))),
    };
    // What was opened is still a regular file (not swapped for a folder or
    // a device since the check).
    if !f.metadata().is_ok_and(|m| m.is_file()) {
        return Err(Error::Invalid("shares: not a file".into()));
    }
    let mut bytes = Vec::new();
    f.take(rh::MAX_SHARE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| Error::Other(format!("shares: {e}")))?;
    if bytes.len() > rh::MAX_SHARE_BYTES {
        return Err(Error::Invalid("shares: the file is over 256 KiB".into()));
    }
    Ok(bytes)
}

/// The data folder a publisher writes its shares into: its folder in this
/// host when it runs here, else that of the host it runs in.
pub fn publisher_dir(env: &HostEnv, m: &Manifest) -> PathBuf {
    let here = env.mode.host_kind();
    if m.runs_in(here) {
        return env.data_dir(&m.id);
    }
    let gui = env.layout.data_dir(&m.id);
    if m.runs_in(HostKind::Gui) {
        return gui;
    }
    let mut name = gui.file_name().unwrap_or_default().to_os_string();
    name.push(crate::remote::DAEMON_SUFFIX);
    gui.with_file_name(name)
}

/// The plugin API's placement as the core's number.
fn placement_number(p: rh::Placement) -> u8 {
    match p {
        rh::Placement::NewTab => 0,
        rh::Placement::SplitRight => 1,
        rh::Placement::SplitDown => 2,
        rh::Placement::NewWindow => 3,
    }
}

impl PluginCtx {
    fn grant_pane_open(&self, exe: &str) -> R<()> {
        match self.shared.grants.pane_open(Some(exe)) {
            Check::Granted => Ok(()),
            Check::Denied(n) => {
                self.shared.env.tally.denied(&self.shared.id, "pane.open");
                Err(Error::Denied(n))
            }
            Check::Ask => Err(Error::Denied(format!("pane.open:{exe}"))),
        }
    }

    /// Asks the host thread about a share's publisher.
    fn ask_publisher(&mut self, plugin: &str) -> R<Option<Publisher>> {
        let (tx, rx) = std::sync::mpsc::channel();
        let sent = self
            .shared
            .env
            .tx
            .send(crate::hostloop::HostMsg::SharePublisher {
                plugin: plugin.to_owned(),
                reply: tx,
            });
        if sent.is_err() {
            return Err(Error::Other("the plugin host stopped".into()));
        }
        let start = Instant::now();
        let r = rx.recv_timeout(OPEN_WAIT);
        self.extend(start.elapsed());
        r.map_err(|_| Error::Other("the plugin host did not answer".into()))
    }

    /// `shares.read` (module docs; the refusals are those of the WIT).
    pub(crate) fn shares_read(&mut self, plugin: &str, name: &str) -> R<Vec<u8>> {
        if !share_name_ok(name) {
            return Err(Error::Invalid("name: 1 to 32 of a-z, 0-9 and '-'".into()));
        }
        if PluginId::parse(plugin).is_err() {
            return Err(Error::Invalid("plugin: a plugin id".into()));
        }
        // A share is between plugins that come with the terminal only: a
        // host list names other people's computers.
        if self.shared.trust != TrustLevel::Bundled {
            self.shared.env.tally.denied(&self.shared.id, "shares");
            return Err(Error::Denied(SHARES_BUNDLED_ONLY.into()));
        }
        if !self.shared.manifest.reads_share(plugin, name) {
            self.shared.env.tally.denied(&self.shared.id, "shares");
            return Err(Error::Denied(format!(
                "a [[share]] {:?} with plugin {:?}",
                crate::sanitize::line(name, 32),
                crate::sanitize::line(plugin, 64)
            )));
        }
        let Some(publisher) = self.ask_publisher(plugin)? else {
            return Err(Error::Unsupported(SHARE_UNAVAILABLE.into()));
        };
        if publisher.trust != TrustLevel::Bundled {
            self.shared.env.tally.denied(&self.shared.id, "shares");
            return Err(Error::Denied(SHARES_BUNDLED_ONLY.into()));
        }
        if !publisher.manifest.publishes_share(name) {
            self.shared.env.tally.denied(&self.shared.id, "shares");
            return Err(Error::Denied(format!(
                "{plugin} publishes no share {name:?} (a [[share]] without plugin)"
            )));
        }
        if !publisher.enabled {
            return Err(Error::Unsupported(SHARE_UNAVAILABLE.into()));
        }
        let dir = publisher_dir(&self.shared.env, &publisher.manifest);
        let r = read_share_file(&dir, name);
        if r.is_ok() {
            self.used("shares", &format!("{plugin}/{name}"));
        }
        r
    }

    /// `channels4.open-host-quiet`: the checks of `channels3.open-host`
    /// with a host, then the open with `quiet`.
    pub(crate) fn channel_open_host_quiet(
        &mut self,
        host: String,
        plugin: &str,
        name: &str,
        timeout_ms: u32,
    ) -> R<u64> {
        use crate::calls_1_3::{OPEN_HOST_BUNDLED_ONLY, OPEN_HOST_UNSUPPORTED};
        use crate::remote::{ChanState, MAX_OPENED_CHANNELS};
        if !self.shared.manifest.may_open_channel(plugin, name) {
            self.shared.env.tally.denied(&self.shared.id, "channels");
            return Err(Error::Denied(format!(
                "a [[channel]] {:?} with plugin {:?}",
                crate::sanitize::line(name, 64),
                crate::sanitize::line(plugin, 64)
            )));
        }
        if self.shared.trust != TrustLevel::Bundled {
            self.shared.env.tally.denied(&self.shared.id, "channels");
            return Err(Error::Denied(OPEN_HOST_BUNDLED_ONLY.into()));
        }
        if self.shared.env.mode.is_headless() {
            return Err(Error::Unsupported(OPEN_HOST_UNSUPPORTED.into()));
        }
        if crabitty_session_transport::validate_alias(&host).is_err() {
            return Err(Error::Invalid(
                "host: an SSH alias (at most 255 characters, not starting with '-')".into(),
            ));
        }
        let chan = {
            let mut chans = lock(&self.shared.ext.channels);
            if chans.values().filter(|c| c.opened_here).count() >= MAX_OPENED_CHANNELS {
                return Err(Error::Limited);
            }
            let chan = self.shared.env.next_id();
            chans.insert(
                chan,
                ChanState {
                    name: name.to_owned(),
                    client: 0,
                    read_only: false,
                    admin: false,
                    opened_here: true,
                    open: false,
                },
            );
            chan
        };
        self.used("channels", &format!("{plugin}/{name}@{host}"));
        let sent = self.shared.env.tx.send(crate::hostloop::HostMsg::OpenHost {
            plugin: self.shared.id.clone(),
            generation: self.shared.generation,
            chan,
            host: Some(host),
            serving: plugin.to_owned(),
            name: name.to_owned(),
            quiet: Some(rh::clamp_quiet_timeout(timeout_ms)),
        });
        if sent.is_err() {
            lock(&self.shared.ext.channels).remove(&chan);
            return Err(Error::Other("the plugin host stopped".into()));
        }
        Ok(chan)
    }

    /// `channels4.close-kind`: only the opener's instance keeps it.
    pub(crate) fn channel_close_kind(&mut self, chan: u64) -> Option<rh::ReachKind> {
        self.shared.ext.ext6.take_close_kind(chan)
    }

    /// The checks of a connection (`open-ssh` and `profiles2`): the
    /// grants, the bounds, the alias, the distribution; marks only for
    /// plugins that come with the terminal.
    fn check_ssh(&self, l: &rh::SshLaunch) -> R<RemoteLaunch> {
        self.grant_pane_open("ssh")?;
        if l.wsl_distro.is_some() {
            self.grant_pane_open("wsl")?;
        }
        if let Some(why) = l.bounds_error() {
            return Err(Error::Invalid(why.into()));
        }
        if crabitty_session_transport::validate_alias(&l.alias).is_err() {
            return Err(Error::Invalid(
                "alias: an SSH alias (at most 255 characters, not starting with '-')".into(),
            ));
        }
        let env = match &l.wsl_distro {
            Some(d) if valid_distro(d) => RemoteEnv::Wsl { distro: d.clone() },
            Some(_) => {
                return Err(Error::Invalid(
                    "wsl-distro: 1 to 64 letters, digits, '.', '-' or '_'".into(),
                ));
            }
            None => RemoteEnv::Native,
        };
        // Sending a long command to a host is the terminal's own act: only
        // plugins that come with the terminal may ask for it.
        let marks = if self.shared.trust == TrustLevel::Bundled {
            match l.marks {
                rh::SshMarks::Plain => RemoteMarks::Plain,
                rh::SshMarks::Posix => RemoteMarks::Posix,
                rh::SshMarks::PowerShell => RemoteMarks::PowerShell,
            }
        } else {
            RemoteMarks::Plain
        };
        RemoteLaunch::new(
            &l.alias,
            env,
            marks,
            l.target.as_deref(),
            l.jump.as_deref(),
            l.group.as_deref(),
            &self.shared.id,
        )
        .map_err(Error::Invalid)
    }

    /// `terminal3.open-ssh`: the checks, then `PluginRequest::OpenSsh`,
    /// answered like `terminal.open`.
    pub(crate) fn open_ssh(&mut self, request: rh::SshOpen) -> R<u64> {
        let launch = self.check_ssh(&request.launch)?;
        self.rate()?;
        let token = self.shared.env.next_id();
        let (tx, rx) = std::sync::mpsc::channel();
        lock(&self.shared.env.open_replies).insert(token, tx);
        self.used("pane.open", "ssh");
        self.request(PluginRequest::OpenSsh {
            plugin: self.shared.id.clone(),
            token,
            launch,
            window: request.window.map(WindowId),
            placement: placement_number(request.placement),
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
            Ok(Err(why)) => Err(crate::ctx::open_error(&why)),
            Err(_) => Err(Error::Other("the window did not answer".into())),
        }
    }

    /// `profiles2.set-profiles`: a profile with ssh facts gets the plain
    /// argv the host builds and keeps the checked facts.
    pub(crate) fn set_profiles2(&mut self, list: Vec<rh::Profile2>) -> R<()> {
        if list.len() > 1000 {
            return Err(Error::Invalid("at most 1000 profiles".into()));
        }
        let mut out = Vec::with_capacity(list.len());
        for p in list {
            let (argv, ssh) = match &p.ssh {
                Some(l) => {
                    let launch = self.check_ssh(l)?;
                    (launch.plain_argv(), Some(cached_of(&launch)))
                }
                None => (p.argv, None),
            };
            out.push((
                profiles::Profile {
                    name: p.name,
                    argv,
                    cwd: p.cwd,
                    env: p
                        .env
                        .into_iter()
                        .map(|kv| types::KeyValue {
                            key: kv.key,
                            value: kv.value,
                        })
                        .collect(),
                    keywords: p.keywords,
                    theme: p.theme,
                },
                ssh,
            ));
        }
        self.set_profiles_with(out)
    }
}

/// A component's connection on the RPC's shape.
fn rpc_launch(l: terminal3::SshLaunch) -> rh::SshLaunch {
    rh::SshLaunch {
        alias: l.alias,
        wsl_distro: l.wsl_distro,
        marks: match l.marks {
            terminal3::SshMarks::Plain => rh::SshMarks::Plain,
            terminal3::SshMarks::Posix => rh::SshMarks::Posix,
            terminal3::SshMarks::Powershell => rh::SshMarks::PowerShell,
        },
        target: l.target,
        jump: l.jump,
        group: l.group,
    }
}

impl crate::bindings::plugin::crabitty::plugin::shares::Host for PluginCtx {
    fn read(&mut self, plugin: String, name: String) -> R<Vec<u8>> {
        self.shares_read(&plugin, &name)
    }
}

impl channels4::Host for PluginCtx {
    fn open_host_quiet(
        &mut self,
        host: String,
        plugin: String,
        name: String,
        timeout_ms: u32,
    ) -> R<u64> {
        self.channel_open_host_quiet(host, &plugin, &name, timeout_ms)
    }

    fn close_kind(&mut self, chan: u64) -> Option<channels4::ReachKind> {
        use channels4::ReachKind as K;
        self.channel_close_kind(chan).map(|k| match k {
            rh::ReachKind::Offline => K::Offline,
            rh::ReachKind::NeedsSignIn => K::NeedsSignIn,
            rh::ReachKind::HostKeyUnknown => K::HostKeyUnknown,
            rh::ReachKind::HostKeyChanged => K::HostKeyChanged,
            rh::ReachKind::NoProgram => K::NoProgram,
            rh::ReachKind::TooOld => K::TooOld,
            rh::ReachKind::NoPlugin => K::NoPlugin,
            rh::ReachKind::Refused => K::Refused,
            rh::ReachKind::Other => K::Other,
        })
    }
}

impl terminal3::Host for PluginCtx {
    fn open_ssh(&mut self, request: terminal3::SshOpen) -> R<u64> {
        let placement = match request.placement {
            terminal::Placement::NewTab => rh::Placement::NewTab,
            terminal::Placement::SplitRight => rh::Placement::SplitRight,
            terminal::Placement::SplitDown => rh::Placement::SplitDown,
            terminal::Placement::NewWindow => rh::Placement::NewWindow,
        };
        PluginCtx::open_ssh(
            self,
            rh::SshOpen {
                launch: rpc_launch(request.launch),
                placement,
                window: request.window,
            },
        )
    }
}

impl profiles2::Host for PluginCtx {
    fn set_profiles(&mut self, profiles: Vec<profiles2::Profile2>) -> R<()> {
        let list = profiles
            .into_iter()
            .map(|p| rh::Profile2 {
                name: p.name,
                argv: p.argv,
                cwd: p.cwd,
                env: p
                    .env
                    .into_iter()
                    .map(|kv| crabitty_plugin_rpc::api::KeyValue {
                        key: kv.key,
                        value: kv.value,
                    })
                    .collect(),
                keywords: p.keywords,
                theme: p.theme,
                ssh: p.ssh.map(rpc_launch),
            })
            .collect();
        self.set_profiles2(list)
    }
}

fn run<A: Value, T: Value>(name: &str, args: &[u8], f: impl FnOnce(A) -> T) -> Response {
    match A::from_bytes(args) {
        Ok(a) => Response::Returned(f(a).to_bytes()),
        Err(e) => Response::Failed(format!("{name}: {e}")),
    }
}

/// Runs one API 1.6 host call of a service (`plugin_rpc::hosts::names::HOST`).
/// `None` when `name` is not one of them.
pub fn dispatch(c: &mut PluginCtx, name: &str, args: &[u8]) -> Option<Response> {
    use rh::names as n;
    Some(match name {
        n::SHARES_READ => run(name, args, |(p, s): rh::SharesReadArgs| {
            c.shares_read(&p, &s).map(Bytes)
        }),
        n::OPEN_HOST_QUIET => run(name, args, |(h, p, s, t): rh::OpenHostQuietArgs| {
            c.channel_open_host_quiet(h, &p, &s, t)
        }),
        n::CLOSE_KIND => run(name, args, |(ch,): rh::CloseKindArgs| {
            c.channel_close_kind(ch)
        }),
        n::OPEN_SSH => run(name, args, |(r,): rh::OpenSshArgs| {
            PluginCtx::open_ssh(c, r)
        }),
        n::SET_PROFILES2 => run(name, args, |(l,): rh::SetProfiles2Args| c.set_profiles2(l)),
        _ => return None,
    })
}

/// Delivers the queued API 1.6 events of an instance: `pane-via` in
/// batches of at most [`rh::MAX_VIA_BATCH`], then each
/// `ssh-marks-failed`. Returns whether more are queued. A plugin without
/// the export gets nothing more of it.
pub(crate) fn deliver(shared: &PluginShared, inst: &mut dyn Guest) -> Result<bool, Failure> {
    let x = &shared.ext.ext6;
    let batch: Vec<rh::PaneVia> = {
        let mut q = lock(&x.vias);
        let n = q.len().min(rh::MAX_VIA_BATCH);
        q.drain(..n).collect()
    };
    if !batch.is_empty() {
        shared
            .env
            .services
            .capability_log
            .record(&shared.id, "terminal.capture", "pane-via");
        if !inst.on_pane_via(&batch)? {
            x.no_via_export.store(true, Ordering::Release);
            lock(&x.vias).clear();
        }
    }
    while let Some((pane, alias)) = x.pop_marks_failed() {
        if !inst.on_ssh_marks_failed(pane, &alias)? {
            x.no_ssh_export.store(true, Ordering::Release);
            lock(&x.marks_failed).clear();
            break;
        }
    }
    Ok(x.waiting())
}

#[cfg(test)]
mod tests;
