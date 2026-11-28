//! The host side of the interfaces of plugin API 1.3 (`views`, `capture`,
//! `channels3`): every call checks its grant first (`denied` without it;
//! none of these is ever asked at first use) and the shape of its
//! arguments. `capture.run-info` answers who and where this process is;
//! `channels3.open-host` opens a channel to a host in the window process
//! (remote-sessions spec 29; in the session daemon it answers
//! `unsupported`) and `channels3.close-detail` says why one closed;
//! `capture.set-capture` asks the host thread's capture pump
//! (`crate::capture`, plugins spec 26); the others answer `unsupported`
//! until they are built. The same answers
//! reach components (through the `Host` traits) and service plugins
//! (through [`dispatch`]). `capture-guest` is delivered by the workers
//! (`guest_ext::deliver_ext`); `views-guest` is not called yet.
//!
//! Later work replaces the `unsupported` answers; the checks before them
//! stay.

use crabitty_plugin_api::Capability;
use crabitty_plugin_rpc::call::Response;
use crabitty_plugin_rpc::value::Value;
use crabitty_plugin_rpc::{capture as rc, views as rv};

use crate::bindings::plugin::crabitty::plugin::{capture, channels3, types, views};
use crate::caps::Check;
use crate::ctx::PluginCtx;

type Error = types::Error;
type R<T> = Result<T, Error>;

/// What `views.*` answers until views are built.
pub const VIEWS_UNSUPPORTED: &str = "views are not available in this version yet";
/// What `channels3.open-host` answers in the session daemon (the window
/// opens channels to a host; remote-sessions spec 29).
pub const OPEN_HOST_UNSUPPORTED: &str =
    "in the session daemon, channels to a host are opened from the terminal window";

/// What `channels3.open-host` answers a plugin that does not come with the
/// terminal when it names a host.
pub const OPEN_HOST_BUNDLED_ONLY: &str =
    "a channel to a host by SSH alias: only for plugins that come with the terminal";

impl PluginCtx {
    /// The grant of `cap`, never asked at first use.
    fn need_1_3(&self, cap: Capability) -> R<()> {
        match self.shared.grants.check(&cap) {
            Check::Granted => Ok(()),
            Check::Denied(name) => {
                self.shared.env.tally.denied(&self.shared.id, cap.name());
                Err(Error::Denied(name))
            }
            Check::Ask => Err(Error::Denied(cap.to_string())),
        }
    }

    /// `views.open-view`, `views.close-view`, `views.invalidate`.
    pub(crate) fn view_call(&mut self) -> R<()> {
        self.need_1_3(Capability::UiView)?;
        Err(Error::Unsupported(VIEWS_UNSUPPORTED.into()))
    }

    /// `capture.run-info`: the same for every instance of every plugin of
    /// this process, also after a restart.
    pub(crate) fn capture_run_info(&mut self) -> R<rc::RunDetails> {
        self.need_1_3(Capability::TerminalInfo)?;
        Ok(run_details(&self.shared.env))
    }

    /// `capture.set-capture` (plugins spec 26.1): the ask goes to the host
    /// thread with this instance's generation; head and tail are clamped
    /// to 4 KiB to 8 MiB.
    pub(crate) fn capture_set(&mut self, on: bool, options: rc::CaptureOptions) -> R<()> {
        self.need_1_3(Capability::TerminalCapture)?;
        let options = crabitty_core::capture::CaptureOptions {
            head_bytes: options.head_bytes,
            tail_bytes: options.tail_bytes,
            keep_fullscreen: options.fullscreen == rc::FullscreenMode::Keep,
            unmarked: options.unmarked,
        }
        .clamped();
        let (tx, rx) = std::sync::mpsc::channel();
        let sent = self
            .shared
            .env
            .tx
            .send(crate::hostloop::HostMsg::SetCapture {
                plugin: self.shared.id.clone(),
                generation: self.shared.generation,
                on,
                options,
                reply: tx,
            });
        if sent.is_err() {
            return Err(Error::Other("the plugin host stopped".into()));
        }
        let start = std::time::Instant::now();
        let r = rx.recv_timeout(crate::ctx::OPEN_WAIT);
        self.extend(start.elapsed());
        match r {
            Ok(r) => {
                if r.is_ok() && on {
                    self.used("terminal.capture", "");
                }
                r
            }
            Err(_) => Err(Error::Other("the plugin host did not answer".into())),
        }
    }

    /// `channels3.open-host` (remote-sessions spec 29.1): the manifest
    /// must declare the channel, as for `channels.open`; the daemon's host
    /// answers `unsupported`; an alias must pass the SSH alias rule; the
    /// channel counts against the limit of `channels.open`. The id is
    /// returned at once and the open goes to the host thread with this
    /// instance's generation; the channel is then used like one from
    /// `channels.open`.
    pub(crate) fn channel_open_host(
        &mut self,
        host: Option<String>,
        plugin: &str,
        name: &str,
    ) -> R<u64> {
        use crate::remote::{ChanState, MAX_OPENED_CHANNELS};
        if !self.shared.manifest.may_open_channel(plugin, name) {
            // The same refusal as `channels.open`.
            self.shared.env.tally.denied(&self.shared.id, "channels");
            return Err(Error::Denied(format!(
                "a [[channel]] {:?} with plugin {:?}",
                crate::sanitize::line(name, 64),
                crate::sanitize::line(plugin, 64)
            )));
        }
        // A host by alias makes this process run `ssh` to it: a connection
        // out that no network grant covers, to whatever name the plugin
        // gives. Only plugins that come with the terminal may ask for it.
        if host.is_some() && self.shared.trust != crabitty_plugin_api::TrustLevel::Bundled {
            self.shared.env.tally.denied(&self.shared.id, "channels");
            return Err(Error::Denied(OPEN_HOST_BUNDLED_ONLY.into()));
        }
        if self.shared.env.mode.is_headless() {
            return Err(Error::Unsupported(OPEN_HOST_UNSUPPORTED.into()));
        }
        if let Some(h) = &host
            && crabitty_session_transport::validate_alias(h).is_err()
        {
            return Err(Error::Invalid(
                "host: an SSH alias (at most 255 characters, not starting with '-')".into(),
            ));
        }
        let chan = {
            let mut chans = crate::env::lock(&self.shared.ext.channels);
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
        let target = match &host {
            Some(h) => format!("{plugin}/{name}@{h}"),
            None => format!("{plugin}/{name}"),
        };
        self.used("channels", &target);
        let sent = self.shared.env.tx.send(crate::hostloop::HostMsg::OpenHost {
            plugin: self.shared.id.clone(),
            generation: self.shared.generation,
            chan,
            host,
            serving: plugin.to_owned(),
            name: name.to_owned(),
        });
        if sent.is_err() {
            crate::env::lock(&self.shared.ext.channels).remove(&chan);
            return Err(Error::Other("the plugin host stopped".into()));
        }
        Ok(chan)
    }

    /// `channels3.close-detail`: why a channel this instance opened with
    /// `open-host` closed, once. Only the opener's instance keeps it, so
    /// another plugin's channel answers `none`.
    pub(crate) fn channel_close_detail(&mut self, chan: u64) -> Option<String> {
        self.shared.ext.take_close_detail(chan)
    }
}

impl views::Host for PluginCtx {
    fn open_view(
        &mut self,
        _view: String,
        _window: Option<types::WindowId>,
        _start: views::ViewStart,
    ) -> R<()> {
        self.view_call()
    }

    fn close_view(&mut self, _view: String) -> R<()> {
        self.view_call()
    }

    fn invalidate(&mut self, _view: String, _source: Option<String>) -> R<()> {
        self.view_call()
    }
}

impl capture::Host for PluginCtx {
    fn run_info(&mut self) -> R<capture::RunDetails> {
        self.capture_run_info().map(|d| capture::RunDetails {
            run: d.run,
            host: match d.host {
                rc::HostKind::Gui => capture::HostKind::Gui,
                rc::HostKind::Daemon => capture::HostKind::Daemon,
            },
            machine: d.machine,
            user: d.user,
            uid: d.uid,
            pid: d.pid,
            exe: d.exe,
            dev_build: d.dev_build,
        })
    }

    fn set_capture(&mut self, on: bool, options: capture::CaptureOptions) -> R<()> {
        self.capture_set(
            on,
            rc::CaptureOptions {
                head_bytes: options.head_bytes,
                tail_bytes: options.tail_bytes,
                fullscreen: match options.fullscreen {
                    capture::FullscreenMode::Marker => rc::FullscreenMode::Marker,
                    capture::FullscreenMode::Keep => rc::FullscreenMode::Keep,
                },
                unmarked: options.unmarked,
            },
        )
    }
}

impl channels3::Host for PluginCtx {
    fn open_host(&mut self, host: Option<String>, plugin: String, name: String) -> R<u64> {
        self.channel_open_host(host, &plugin, &name)
    }

    fn close_detail(&mut self, chan: u64) -> Option<String> {
        self.channel_close_detail(chan)
    }
}

/// Longest `exe` path told, in bytes.
pub const MAX_EXE: usize = 4096;

/// What `capture.run-info` answers in this process: the run the host was
/// given, the host's kind, and who and where the process is (cleaned and
/// bounded; empty when unknown).
pub fn run_details(env: &crate::env::HostEnv) -> rc::RunDetails {
    use crabitty_core::elevation;
    rc::RunDetails {
        run: crabitty_core::instance::run_text(env.run),
        host: if env.mode.is_headless() {
            rc::HostKind::Daemon
        } else {
            rc::HostKind::Gui
        },
        machine: elevation::machine_name().unwrap_or_default(),
        user: elevation::local_account().unwrap_or_default(),
        uid: elevation::own_uid(),
        pid: std::process::id(),
        exe: std::env::current_exe()
            .ok()
            .and_then(|p| elevation::clean(&p.to_string_lossy(), MAX_EXE))
            .unwrap_or_default(),
        dev_build: cfg!(debug_assertions),
    }
}

fn run<A: Value, T: Value>(name: &str, args: &[u8], f: impl FnOnce(A) -> T) -> Response {
    match A::from_bytes(args) {
        Ok(a) => Response::Returned(f(a).to_bytes()),
        Err(e) => Response::Failed(format!("{name}: {e}")),
    }
}

/// Runs one API 1.3 host call of a service (`plugin_rpc::views::names::HOST`
/// and `plugin_rpc::capture::names::HOST`). `None` when `name` is not one
/// of them.
pub fn dispatch(c: &mut PluginCtx, name: &str, args: &[u8]) -> Option<Response> {
    use rc::names as cn;
    use rv::names as vn;
    Some(match name {
        vn::OPEN_VIEW => run(name, args, |_: rv::OpenViewArgs| c.view_call()),
        vn::CLOSE_VIEW => run(name, args, |_: rv::CloseViewArgs| c.view_call()),
        vn::INVALIDATE => run(name, args, |_: rv::InvalidateArgs| c.view_call()),
        cn::RUN_INFO => run(name, args, |()| c.capture_run_info()),
        cn::SET_CAPTURE => run(name, args, |(on, o): rc::SetCaptureArgs| {
            c.capture_set(on, o)
        }),
        cn::OPEN_HOST => run(name, args, |(h, p, n): rc::OpenHostArgs| {
            c.channel_open_host(h, &p, &n)
        }),
        cn::CLOSE_DETAIL => run(name, args, |(ch,): rc::CloseDetailArgs| {
            c.channel_close_detail(ch)
        }),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crabitty_plugin_api::{Manifest, TrustLevel};
    use crabitty_plugin_package::store::Layout;
    use crabitty_plugin_rpc::api::WitError;

    use super::*;
    use crate::bindings::plugin::crabitty::plugin::capture::Host as _;
    use crate::bindings::plugin::crabitty::plugin::channels3::Host as _;
    use crate::bindings::plugin::crabitty::plugin::views::Host as _;
    use crate::bridge::HostMode;
    use crate::caps::GrantSet;
    use crate::env::{HostEnv, HostServices, PluginShared, RequestQueue};
    use crate::hostloop::HostMsg;
    use crate::pluginlog::PluginLog;
    use crate::runtime::Limits;

    fn ctx(trust: TrustLevel, caps: &[&str]) -> PluginCtx {
        ctx_in(trust, caps, HostMode::Gui).0
    }

    /// A context in `mode`, with the host thread's end of its channel.
    fn ctx_in(
        trust: TrustLevel,
        caps: &[&str],
        mode: HostMode,
    ) -> (PluginCtx, std::sync::mpsc::Receiver<HostMsg>) {
        let list: Vec<String> = caps.iter().map(|c| format!("\"{c}\"")).collect();
        let text = format!(
            "manifest = 1\nid = \"dev.example.audit\"\nname = \"A\"\nversion = \"1.0.0\"\n\
             api = \"1.0.0-draft.1\"\nkind = \"component\"\ncapabilities = [{}]\n\
             [entry]\ncomponent = \"x.wasm\"\n[[channel]]\nname = \"audit\"\n\
             plugin = \"dev.example.audit-daemon\"\n",
            list.join(",")
        );
        let m = Arc::new(Manifest::parse(text.as_bytes()).unwrap());
        let base = std::env::temp_dir().join(format!("plugin-calls-1-3-{}", std::process::id()));
        let (tx, rx) = std::sync::mpsc::channel();
        let mut env = HostEnv::new(
            Arc::new(RequestQueue::default()),
            Arc::new(crabitty_core::plugins::NoPanes),
            HostServices::default(),
            tx,
            Layout {
                data: base.join("data"),
                state: base.join("state"),
                cache: base.join("cache"),
                config: base.join("config"),
                bundled: None,
            },
        );
        env.mode = mode;
        let env = Arc::new(env);
        // Everything the manifest names and its trust allows is granted.
        let grants = Arc::new(GrantSet::compute(&m, trust, &m.capabilities));
        let c = PluginCtx::new(Arc::new(PluginShared::new(
            m,
            trust,
            grants,
            Arc::new(PluginLog::default()),
            Limits::default(),
            1,
            env,
        )));
        (c, rx)
    }

    fn unsupported<T: std::fmt::Debug>(r: R<T>, why: &str) {
        match r {
            Err(Error::Unsupported(s)) => assert_eq!(s, why),
            other => panic!("expected unsupported, got {other:?}"),
        }
    }

    fn denied<T: std::fmt::Debug>(r: R<T>) {
        assert!(matches!(r, Err(Error::Denied(_))), "{r:?}");
    }

    #[test]
    fn every_call_is_refused_without_its_grant() {
        let mut c = ctx(TrustLevel::Bundled, &[]);
        denied(c.open_view("v".into(), None, views::ViewStart::Search(String::new())));
        denied(c.close_view("v".into()));
        denied(c.invalidate("v".into(), None));
        denied(c.run_info());
        denied(c.set_capture(
            true,
            capture::CaptureOptions {
                head_bytes: 1,
                tail_bytes: 1,
                fullscreen: capture::FullscreenMode::Marker,
                unmarked: true,
            },
        ));
        denied(c.open_host(None, "dev.example.other".into(), "audit".into()));
        denied(c.open_host(None, "dev.example.audit-daemon".into(), "other".into()));
    }

    #[test]
    fn with_the_grant_views_answer_unsupported_and_run_info_answers() {
        let mut c = ctx(
            TrustLevel::Bundled,
            &["ui.view", "terminal.info", "terminal.capture"],
        );
        unsupported(
            c.open_view(
                "v".into(),
                Some(1),
                views::ViewStart::Timeline(("s".into(), None)),
            ),
            VIEWS_UNSUPPORTED,
        );
        unsupported(c.close_view("v".into()), VIEWS_UNSUPPORTED);
        unsupported(
            c.invalidate("v".into(), Some("s".into())),
            VIEWS_UNSUPPORTED,
        );
        let info = c.run_info().expect("run-info answers with the grant");
        assert_eq!(info.run.len(), 16, "{}", info.run);
    }

    /// Answers the first `set-capture` the host thread gets with `answer`
    /// and hands back what it asked.
    fn answer_set_capture(
        rx: std::sync::mpsc::Receiver<HostMsg>,
        answer: R<()>,
    ) -> std::thread::JoinHandle<Option<(u64, bool, crabitty_core::capture::CaptureOptions)>> {
        std::thread::spawn(move || {
            while let Ok(m) = rx.recv_timeout(std::time::Duration::from_secs(5)) {
                if let HostMsg::SetCapture {
                    generation,
                    on,
                    options,
                    reply,
                    ..
                } = m
                {
                    let _ = reply.send(answer);
                    return Some((generation, on, options));
                }
            }
            None
        })
    }

    /// `set-capture` needs `terminal.capture`; with it the ask goes to the
    /// host thread with the instance's generation and clamped options,
    /// and the plugin gets the host's answer.
    #[test]
    fn set_capture_needs_terminal_capture() {
        let options = capture::CaptureOptions {
            head_bytes: 1,
            tail_bytes: u32::MAX,
            fullscreen: capture::FullscreenMode::Keep,
            unmarked: false,
        };
        let mut c = ctx(TrustLevel::Bundled, &["terminal.info"]);
        denied(c.set_capture(true, options));
        let (mut c, rx) = ctx_in(TrustLevel::Bundled, &["terminal.capture"], HostMode::Gui);
        let generation = c.shared.generation;
        let host = answer_set_capture(rx, Ok(()));
        c.set_capture(true, options).expect("the host said yes");
        let (g, on, o) = host.join().unwrap().expect("asked");
        assert_eq!((g, on), (generation, true));
        assert_eq!(o.head_bytes, crabitty_core::capture::MIN_PART);
        assert_eq!(o.tail_bytes, crabitty_core::capture::MAX_PART);
        assert!(o.keep_fullscreen && !o.unmarked);
        // An instance the host no longer runs is told it is gone.
        let (mut c, rx) = ctx_in(TrustLevel::Bundled, &["terminal.capture"], HostMode::Gui);
        let host = answer_set_capture(rx, Err(Error::Gone));
        assert!(matches!(c.set_capture(false, options), Err(Error::Gone)));
        host.join().unwrap();
    }

    /// In the window process the open returns a channel id at once and
    /// goes to the host thread with the instance's generation; the channel
    /// is one this plugin opened, like one from `channels.open`.
    #[test]
    fn open_host_opens_in_the_window_process_with_the_generation() {
        let (mut c, rx) = ctx_in(TrustLevel::Bundled, &[], HostMode::Gui);
        for host in [None, Some("prox1".to_owned())] {
            let chan = c
                .open_host(
                    host.clone(),
                    "dev.example.audit-daemon".into(),
                    "audit".into(),
                )
                .unwrap();
            match rx.try_recv() {
                Ok(HostMsg::OpenHost {
                    plugin,
                    generation,
                    chan: sent,
                    host: h,
                    serving,
                    name,
                }) => {
                    assert_eq!(
                        (plugin.as_str(), generation, sent, h, serving.as_str()),
                        (
                            "dev.example.audit",
                            1,
                            chan,
                            host,
                            "dev.example.audit-daemon"
                        )
                    );
                    assert_eq!(name, "audit");
                }
                _ => panic!("no open was sent"),
            }
            let st = crate::env::lock(&c.shared.ext.channels)
                .get(&chan)
                .cloned()
                .unwrap();
            assert!(st.opened_here && !st.open && st.name == "audit");
        }
    }

    /// The session daemon's host answers `unsupported` (the window opens
    /// channels to a host), after the manifest check.
    #[test]
    fn open_host_answers_unsupported_in_the_session_daemon() {
        let (mut c, rx) = ctx_in(TrustLevel::Bundled, &[], HostMode::Headless);
        unsupported(
            c.open_host(None, "dev.example.audit-daemon".into(), "audit".into()),
            OPEN_HOST_UNSUPPORTED,
        );
        denied(c.open_host(None, "dev.example.other".into(), "audit".into()));
        assert!(rx.try_recv().is_err());
        assert!(crate::env::lock(&c.shared.ext.channels).is_empty());
    }

    #[test]
    fn open_host_needs_the_channel_declared() {
        let (mut c, rx) = ctx_in(TrustLevel::Bundled, &[], HostMode::Gui);
        denied(c.open_host(None, "dev.example.other".into(), "audit".into()));
        denied(c.open_host(None, "dev.example.audit-daemon".into(), "other".into()));
        denied(c.open_host(
            Some("prox1".into()),
            "dev.example.audit".into(),
            "audit".into(),
        ));
        assert!(rx.try_recv().is_err(), "nothing was sent");
        assert!(crate::env::lock(&c.shared.ext.channels).is_empty());
    }

    /// A plugin that does not come with the terminal cannot make it run
    /// `ssh`: a host by alias is refused whatever its manifest declares,
    /// in the window and in the daemon; the local service stays open to it.
    #[test]
    fn open_host_by_alias_is_for_bundled_plugins_only() {
        for trust in [
            TrustLevel::Trusted,
            TrustLevel::Signed,
            TrustLevel::Unsigned,
        ] {
            for mode in [HostMode::Gui, HostMode::Headless] {
                let (mut c, rx) = ctx_in(trust, &[], mode);
                match c.open_host(
                    Some("prox1".into()),
                    "dev.example.audit-daemon".into(),
                    "audit".into(),
                ) {
                    Err(Error::Denied(why)) => assert_eq!(why, OPEN_HOST_BUNDLED_ONLY),
                    other => panic!("{trust:?}: {other:?}"),
                }
                assert!(rx.try_recv().is_err(), "nothing was sent");
                assert!(crate::env::lock(&c.shared.ext.channels).is_empty());
            }
            let (mut c, rx) = ctx_in(trust, &[], HostMode::Gui);
            c.open_host(None, "dev.example.audit-daemon".into(), "audit".into())
                .expect("the local service needs no more than the declaration");
            assert!(rx.try_recv().is_ok());
        }
    }

    /// An alias that is not one is refused before anything is sent: no
    /// option, no control character, no endless name.
    #[test]
    fn open_host_refuses_a_bad_alias() {
        let (mut c, rx) = ctx_in(TrustLevel::Bundled, &[], HostMode::Gui);
        for bad in [
            "-oProxyCommand=sh".to_owned(),
            String::new(),
            "host\nname".to_owned(),
            "a b".to_owned(),
            "x".repeat(256),
        ] {
            assert!(
                matches!(
                    c.open_host(
                        Some(bad.clone()),
                        "dev.example.audit-daemon".into(),
                        "audit".into()
                    ),
                    Err(Error::Invalid(_))
                ),
                "{bad:?}"
            );
        }
        assert!(rx.try_recv().is_err(), "nothing was sent");
        assert!(crate::env::lock(&c.shared.ext.channels).is_empty());
    }

    /// The sentence of a channel to a host is given once, to its opener
    /// only, cleaned and bounded; at most 16 are kept.
    #[test]
    fn close_detail_answers_once_for_the_openers_channel() {
        use crate::remote::{MAX_CLOSE_DETAIL, MAX_CLOSE_DETAILS};
        let (mut c, _rx) = ctx_in(TrustLevel::Bundled, &[], HostMode::Gui);
        let (mut other, _orx) = ctx_in(TrustLevel::Bundled, &[], HostMode::Gui);
        let chan = c
            .open_host(None, "dev.example.audit-daemon".into(), "audit".into())
            .unwrap();
        assert_eq!(c.close_detail(chan), None);
        c.shared
            .ext
            .keep_close_detail(chan, "The background session service is not running.");
        // Another instance's channel of the same number: nothing.
        assert_eq!(other.close_detail(chan), None);
        assert_eq!(
            c.close_detail(chan).as_deref(),
            Some("The background session service is not running.")
        );
        assert_eq!(c.close_detail(chan), None, "given once");
        // Cleaned and bounded.
        c.shared
            .ext
            .keep_close_detail(chan, &format!("a\u{1b}[2J\n{}", "x".repeat(400)));
        let d = c.close_detail(chan).unwrap();
        assert!(d.chars().count() <= MAX_CLOSE_DETAIL);
        assert!(!d.chars().any(char::is_control), "{d:?}");
        // At most 16 kept, the oldest goes first.
        for i in 0..=MAX_CLOSE_DETAILS as u64 {
            c.shared.ext.keep_close_detail(100 + i, "gone");
        }
        assert_eq!(c.close_detail(100), None);
        assert_eq!(c.close_detail(101).as_deref(), Some("gone"));
    }

    /// Channels to a host and channels into a session count together
    /// against the limit of channels a GUI plugin opens.
    #[test]
    fn open_host_counts_against_the_channel_limit() {
        use crate::bindings::plugin::crabitty::plugin::channels::Host as _;
        use crate::remote::MAX_OPENED_CHANNELS;
        let (mut c, _rx) = ctx_in(TrustLevel::Bundled, &[], HostMode::Gui);
        let mut chans = Vec::new();
        for i in 0..MAX_OPENED_CHANNELS {
            let chan = if i % 2 == 0 {
                c.open_host(None, "dev.example.audit-daemon".into(), "audit".into())
            } else {
                c.open(7, "dev.example.audit-daemon".into(), "audit".into())
            };
            chans.push(chan.unwrap());
        }
        assert!(matches!(
            c.open_host(None, "dev.example.audit-daemon".into(), "audit".into()),
            Err(Error::Limited)
        ));
        assert!(matches!(
            c.open(7, "dev.example.audit-daemon".into(), "audit".into()),
            Err(Error::Limited)
        ));
        // A close makes room again.
        c.close(chans[0]);
        c.open_host(None, "dev.example.audit-daemon".into(), "audit".into())
            .unwrap();
    }

    /// A plugin that is not bundled never holds `terminal.capture`, even
    /// when its manifest lists it.
    #[test]
    fn capture_is_refused_to_a_plugin_that_is_not_bundled() {
        let mut c = ctx(TrustLevel::Trusted, &["terminal.capture", "ui.view"]);
        denied(c.capture_set(
            true,
            rc::CaptureOptions {
                head_bytes: 4096,
                tail_bytes: 4096,
                fullscreen: rc::FullscreenMode::Marker,
                unmarked: true,
            },
        ));
        unsupported(c.view_call(), VIEWS_UNSUPPORTED);
    }

    /// Services get the same answers through the RPC names; a malformed
    /// argument fails the call; another name is not served here.
    #[test]
    fn service_dispatch_serves_every_host_1_3_function() {
        // The daemon's answers: `open-host` is `unsupported` there.
        let (mut c, _rx) = ctx_in(
            TrustLevel::Bundled,
            &["ui.view", "terminal.info", "terminal.capture"],
            HostMode::Headless,
        );
        let answers = [
            (
                rv::names::OPEN_VIEW,
                (
                    "v".to_owned(),
                    None::<u64>,
                    rv::ViewStart::Search("q".into()),
                )
                    .to_bytes(),
                VIEWS_UNSUPPORTED,
            ),
            (
                rv::names::CLOSE_VIEW,
                ("v".to_owned(),).to_bytes(),
                VIEWS_UNSUPPORTED,
            ),
            (
                rv::names::INVALIDATE,
                ("v".to_owned(), None::<String>).to_bytes(),
                VIEWS_UNSUPPORTED,
            ),
            (
                rc::names::OPEN_HOST,
                (
                    None::<String>,
                    "dev.example.audit-daemon".to_owned(),
                    "audit".to_owned(),
                )
                    .to_bytes(),
                OPEN_HOST_UNSUPPORTED,
            ),
        ];
        let mut served = vec![rc::names::RUN_INFO, rc::names::SET_CAPTURE];
        // `set-capture` goes to the host thread, which answers.
        let (mut sc, rx) = ctx_in(
            TrustLevel::Bundled,
            &["terminal.capture"],
            HostMode::Headless,
        );
        let host = answer_set_capture(rx, Ok(()));
        let args = (
            true,
            rc::CaptureOptions {
                head_bytes: 1,
                tail_bytes: 1,
                fullscreen: rc::FullscreenMode::Marker,
                unmarked: false,
            },
        )
            .to_bytes();
        let Some(Response::Returned(bytes)) = dispatch(&mut sc, rc::names::SET_CAPTURE, &args)
        else {
            panic!("set-capture not served")
        };
        assert_eq!(rc::SetCaptureResult::from_bytes(&bytes).unwrap(), Ok(()));
        assert!(host.join().unwrap().is_some());
        let Some(Response::Returned(bytes)) = dispatch(&mut c, rc::names::RUN_INFO, &[]) else {
            panic!("run-info not served")
        };
        let info = rc::RunInfoResult::from_bytes(&bytes).unwrap().unwrap();
        assert_eq!(info, run_details(&c.shared.env));
        for (name, args, why) in answers {
            let Some(Response::Returned(bytes)) = dispatch(&mut c, name, &args) else {
                panic!("{name} not served")
            };
            // Every answer is an `error.unsupported`, whatever the result's
            // ok type: the error case of the result, then case 6.
            let mut want = vec![1u8];
            WitError::Unsupported(why.into()).encode(&mut want);
            assert_eq!(bytes, want, "{name}");
            served.push(name);
        }
        // `close-detail` has no error case: nothing kept is `none`.
        let Some(Response::Returned(bytes)) =
            dispatch(&mut c, rc::names::CLOSE_DETAIL, &(5u64,).to_bytes())
        else {
            panic!("close-detail not served")
        };
        assert_eq!(bytes, None::<String>.to_bytes());
        served.push(rc::names::CLOSE_DETAIL);
        for n in rv::names::HOST.iter().chain(rc::names::HOST) {
            assert!(served.contains(n), "{n} not tested");
        }
        assert!(matches!(
            dispatch(&mut c, rv::names::OPEN_VIEW, &[0xff]),
            Some(Response::Failed(_))
        ));
        assert!(dispatch(&mut c, rv::names::SEARCH, &[]).is_none());
        assert!(dispatch(&mut c, "views.nope", &[]).is_none());
        // In the window process a service's open gives a channel id, its
        // alias as given.
        let (mut c, rx) = ctx_in(TrustLevel::Bundled, &[], HostMode::Gui);
        let args = (
            Some("prox1".to_owned()),
            "dev.example.audit-daemon".to_owned(),
            "audit".to_owned(),
        )
            .to_bytes();
        let Some(Response::Returned(bytes)) = dispatch(&mut c, rc::names::OPEN_HOST, &args) else {
            panic!("open-host not served")
        };
        assert_eq!(bytes[0], 0, "ok: {bytes:?}");
        assert!(matches!(
            rx.try_recv(),
            Ok(HostMsg::OpenHost { host: Some(h), .. }) if h == "prox1"
        ));
    }

    /// One run for the process: two instances of a plugin, and a later
    /// instance after a restart (a higher generation), are told the same.
    #[test]
    fn run_info_is_the_same_for_two_instances_and_after_a_restart() {
        let first = ctx(TrustLevel::Bundled, &["terminal.info"]);
        let mut env = HostEnv::new(
            Arc::new(RequestQueue::default()),
            Arc::new(crabitty_core::plugins::NoPanes),
            HostServices::default(),
            std::sync::mpsc::channel().0,
            first.shared.env.layout.clone(),
        );
        env.run = 0x0123_4567_89ab_cdef;
        env.mode = crate::bridge::HostMode::Headless;
        let env = Arc::new(env);
        let instance = |generation: u64| {
            let s = &first.shared;
            PluginCtx::new(Arc::new(PluginShared::new(
                s.manifest.clone(),
                s.trust,
                s.grants.clone(),
                s.log.clone(),
                Limits::default(),
                generation,
                env.clone(),
            )))
        };
        let (mut a, mut b, mut restarted) = (instance(1), instance(1), instance(2));
        let one = a.run_info().unwrap();
        assert_eq!(one.run, "0123456789abcdef");
        assert!(matches!(one.host, capture::HostKind::Daemon));
        assert_eq!(one.pid, std::process::id());
        assert_eq!(one.dev_build, cfg!(debug_assertions));
        assert!(one.exe.len() <= MAX_EXE && !one.exe.chars().any(char::is_control));
        for other in [b.run_info().unwrap(), restarted.run_info().unwrap()] {
            assert_eq!(other.run, one.run);
            assert_eq!(other.machine, one.machine);
            assert_eq!(other.user, one.user);
            assert_eq!(other.uid, one.uid);
        }
        // The process's own run is the default.
        assert_eq!(
            first.shared.env.run,
            crabitty_core::instance::process_run(),
            "HostEnv::new"
        );
    }
}
