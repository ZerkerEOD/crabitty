//! The host side of the interfaces of plugin API 1.3 (`views`, `capture`,
//! `channels3`): every call checks its grant first (`denied` without it;
//! none of these is ever asked at first use) and the shape of its
//! arguments. `capture.run-info` answers who and where this process is;
//! the others answer `unsupported` until they are built. The same answers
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
/// What `capture.*` answers until capture is built.
pub const CAPTURE_UNSUPPORTED: &str =
    "capture of command output is not available in this version yet";
/// What `channels3.open-host` answers until channels to a host are built.
pub const OPEN_HOST_UNSUPPORTED: &str = "channels to a host are not available in this version yet";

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

    /// `capture.set-capture`.
    pub(crate) fn capture_set(&mut self) -> R<()> {
        self.need_1_3(Capability::TerminalCapture)?;
        Err(Error::Unsupported(CAPTURE_UNSUPPORTED.into()))
    }

    /// `channels3.open-host`: the manifest must declare the channel, as
    /// for `channels.open`.
    pub(crate) fn channel_open_host(&mut self, plugin: &str, name: &str) -> R<u64> {
        if !self.shared.manifest.may_open_channel(plugin, name) {
            // The same refusal as `channels.open`.
            self.shared.env.tally.denied(&self.shared.id, "channels");
            return Err(Error::Denied(format!(
                "a [[channel]] {:?} with plugin {:?}",
                crate::sanitize::line(name, 64),
                crate::sanitize::line(plugin, 64)
            )));
        }
        Err(Error::Unsupported(OPEN_HOST_UNSUPPORTED.into()))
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

    fn set_capture(&mut self, _on: bool, _options: capture::CaptureOptions) -> R<()> {
        self.capture_set()
    }
}

impl channels3::Host for PluginCtx {
    fn open_host(&mut self, _host: Option<String>, plugin: String, name: String) -> R<u64> {
        self.channel_open_host(&plugin, &name)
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
        cn::SET_CAPTURE => run(name, args, |_: rc::SetCaptureArgs| c.capture_set()),
        cn::OPEN_HOST => run(name, args, |(_, p, n): rc::OpenHostArgs| {
            c.channel_open_host(&p, &n)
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
    use crate::caps::GrantSet;
    use crate::env::{HostEnv, HostServices, PluginShared, RequestQueue};
    use crate::pluginlog::PluginLog;
    use crate::runtime::Limits;

    fn ctx(trust: TrustLevel, caps: &[&str]) -> PluginCtx {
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
        let (tx, _rx) = std::sync::mpsc::channel();
        let env = Arc::new(HostEnv::new(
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
        ));
        // Everything the manifest names and its trust allows is granted.
        let grants = Arc::new(GrantSet::compute(&m, trust, &m.capabilities));
        PluginCtx::new(Arc::new(PluginShared::new(
            m,
            trust,
            grants,
            Arc::new(PluginLog::default()),
            Limits::default(),
            1,
            env,
        )))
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
    fn with_the_grant_every_call_answers_unsupported() {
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
        unsupported(
            c.set_capture(
                false,
                capture::CaptureOptions {
                    head_bytes: 0,
                    tail_bytes: 0,
                    fullscreen: capture::FullscreenMode::Keep,
                    unmarked: false,
                },
            ),
            CAPTURE_UNSUPPORTED,
        );
        unsupported(
            c.open_host(
                Some("prox1".into()),
                "dev.example.audit-daemon".into(),
                "audit".into(),
            ),
            OPEN_HOST_UNSUPPORTED,
        );
    }

    /// A plugin that is not bundled never holds `terminal.capture`, even
    /// when its manifest lists it.
    #[test]
    fn capture_is_refused_to_a_plugin_that_is_not_bundled() {
        let mut c = ctx(TrustLevel::Trusted, &["terminal.capture", "ui.view"]);
        denied(c.capture_set());
        unsupported(c.view_call(), VIEWS_UNSUPPORTED);
    }

    /// Services get the same answers through the RPC names; a malformed
    /// argument fails the call; another name is not served here.
    #[test]
    fn service_dispatch_serves_every_host_1_3_function() {
        let mut c = ctx(
            TrustLevel::Bundled,
            &["ui.view", "terminal.info", "terminal.capture"],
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
                rc::names::SET_CAPTURE,
                (
                    true,
                    rc::CaptureOptions {
                        head_bytes: 1,
                        tail_bytes: 1,
                        fullscreen: rc::FullscreenMode::Marker,
                        unmarked: false,
                    },
                )
                    .to_bytes(),
                CAPTURE_UNSUPPORTED,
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
        let mut served = vec![rc::names::RUN_INFO];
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
        for n in rv::names::HOST.iter().chain(rc::names::HOST) {
            assert!(served.contains(n), "{n} not tested");
        }
        assert!(matches!(
            dispatch(&mut c, rv::names::OPEN_VIEW, &[0xff]),
            Some(Response::Failed(_))
        ));
        assert!(dispatch(&mut c, rv::names::SEARCH, &[]).is_none());
        assert!(dispatch(&mut c, "views.nope", &[]).is_none());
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
