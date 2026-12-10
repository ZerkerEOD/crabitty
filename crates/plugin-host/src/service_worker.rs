//! The worker of an active service plugin (spec 3.1, 4.2, 8): to the host
//! thread it is exactly a component worker ([`crate::worker`]): the same
//! messages, the same reports, the same loop ([`crate::worker::serve`]),
//! so activation events, bands, queueing while activating, the crash
//! policy, idle unload, live enable and disable, timers, events with loss
//! counting and the capability log are the component host's. Instead of a
//! `Store` it drives a process through the supervisor
//! ([`crate::service`]): launched in the OS sandbox at activation, its
//! `guest` exports called over the RPC, its `plugin`-world host calls
//! served by the component host's implementation
//! ([`crate::service_calls`]) and its `fs` and `process` calls by the
//! broker ([`crate::service_broker`]) against the same grant set.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

use crabitty_core::ConfirmRequest;
use crabitty_core::plugins::PluginRequest;
use crabitty_plugin_rpc::api::{ActionContext, Activation, GuestResult, names};
use crabitty_plugin_rpc::call::Response;
use crabitty_plugin_rpc::remote as rr;
use crabitty_plugin_rpc::value::{Bytes, Value};

use crate::activation::Failure;
use crate::bindings::plugin::crabitty::plugin::events as ev;
use crate::env::{PluginShared, ServiceOptions, lock};
use crate::runtime::LIFECYCLE_TIMEOUT;
use crate::service::{
    CallError, LaunchPlan, SERVICE_MEMORY, ServiceContext, ServiceError, ServiceHandle, ServiceLog,
    launch_with,
};
use crate::service_askpass::{AskKind, AskRequest, AskpassUi};
use crate::service_broker::{Broker, BrokerConfig, LogAudit};
use crate::service_calls::ServiceHostCalls;
use crate::worker::{Call, Guest, MAX_SAVED_STATE, WorkerEvent, WorkerMsg, report_to, serve};

/// Deadline of one `guest` call other than the lifecycle ones. Longer
/// than a component's (spec 4.6): a service's action typically waits for
/// brokered programs (`ssh -G`, `ssh-keygen`), and the supervisor's pings
/// still catch a plugin that stops answering.
pub const SERVICE_CALL_TIMEOUT: Duration = crate::service::CALL_TIMEOUT;

/// Everything a service worker needs.
pub struct ServiceSpec {
    /// The instance's shared state.
    pub shared: Arc<PluginShared>,
    /// The plugin's installed directory.
    pub dir: PathBuf,
    /// Its executable for this platform.
    pub program: PathBuf,
    /// Activation reason.
    pub reason: String,
    /// State from `save-state` (developer reload).
    pub restored: Option<Vec<u8>>,
    /// Instance generation.
    pub generation: u64,
    /// Launcher, broker paths, timing.
    pub options: ServiceOptions,
    /// The worker's own queue (the supervisor reports a death into it).
    pub tx: Sender<WorkerMsg>,
}

/// Starts a service worker thread.
pub fn spawn(spec: ServiceSpec, rx: Receiver<WorkerMsg>) -> std::io::Result<()> {
    let name = format!(
        "service-{}",
        spec.shared.id.chars().take(24).collect::<String>()
    );
    std::thread::Builder::new()
        .name(name)
        .spawn(move || run(spec, rx))
        .map(|_| ())
}

/// The askpass prompts of this plugin's brokered programs: host-drawn,
/// attributed to the plugin, answered by the user, delivered to the
/// program (never to the plugin).
struct PromptAskpass {
    shared: Arc<PluginShared>,
}

impl AskpassUi for PromptAskpass {
    fn ask(&self, r: &AskRequest) -> Option<String> {
        let sh = &self.shared;
        let program = crate::sanitize::line(&r.program, 32);
        let text = crate::sanitize::line(&r.text, 512);
        let id = sh.env.next_id();
        if r.kind == AskKind::Notice {
            sh.env.requests.push(PluginRequest::Notify {
                plugin: sh.id.clone(),
                title: format!("{program} is waiting"),
                body: text,
                urgency: 1,
            });
            return Some(String::new());
        }
        if r.kind == AskKind::Confirm || r.is_host_key() {
            let (tx, rx) = std::sync::mpsc::channel();
            lock(&sh.pending_confirms).insert(id, tx);
            sh.env.requests.push(PluginRequest::Confirm {
                plugin: sh.id.clone(),
                prompt: id,
                window: None,
                request: ConfirmRequest {
                    title: format!("{program} asks (for {})", sh.name),
                    detail: format!("Text from the program, not from the application: {text}"),
                    accept: "Yes".into(),
                    destructive: false,
                },
            });
            let yes = rx.recv_timeout(crate::ctx::UI_WAIT).unwrap_or(false);
            lock(&sh.pending_confirms).remove(&id);
            sh.log.host(&format!(
                "askpass: {program} asked for a confirmation; answered {}",
                if yes { "yes" } else { "no" }
            ));
            return if r.is_host_key() {
                // Never auto-accepted: "no" unless the user said yes.
                Some(if yes { "yes" } else { "no" }.into())
            } else if yes {
                Some("yes".into())
            } else {
                None
            };
        }
        let (tx, rx) = std::sync::mpsc::channel();
        lock(&sh.pending_secrets).insert(id, tx);
        sh.env.requests.push(PluginRequest::TextPrompt {
            plugin: sh.id.clone(),
            prompt: id,
            window: None,
            label: format!("{program}: {text}"),
            initial: String::new(),
            secret: true,
        });
        let answer = rx.recv_timeout(crate::ctx::UI_WAIT).ok().flatten();
        if lock(&sh.pending_secrets).remove(&id).is_some() {
            // Timed out: take the prompt down.
            sh.env.requests.push(PluginRequest::ClosePrompt {
                plugin: sh.id.clone(),
                prompt: id,
            });
        }
        // The log names the prompt, never the answer.
        sh.log.host(&format!(
            "askpass: {program} asked for text; {}",
            if answer.is_some() {
                "answered"
            } else {
                "cancelled"
            }
        ));
        answer
    }
}

/// The running process as the worker loop drives it.
struct ServiceGuest {
    handle: ServiceHandle,
    shared: Arc<PluginShared>,
    /// The plugin answered `channels2-guest.on-channel-peer` `failed`
    /// (built before it): not asked again.
    no_peer: bool,
    /// The plugin answered `views2-guest.selected-at-first` `failed`
    /// (built before API 1.6 had it): not asked again.
    no_selected: bool,
}

impl ServiceGuest {
    /// A failure from a call that did not complete.
    fn failure(&mut self, export: &str, e: CallError) -> Failure {
        let f = match e {
            CallError::Timeout => Failure::Timeout {
                export: export.to_owned(),
            },
            CallError::Dead => self
                .handle
                .failure()
                .unwrap_or_else(|| Failure::Service("the process ended".into())),
            CallError::Malformed(m) => Failure::Service(format!("broke the protocol: {m}")),
            CallError::Failed(m) => Failure::Service(m),
        };
        self.shared.log.host(&format!("{export}: {}", f.message()));
        // A plugin that missed a deadline or broke the protocol is not
        // trusted with the next call.
        let _ = self.handle.shutdown();
        f
    }

    /// Calls an export; `Ok(None)` when the plugin does not have it.
    fn call(
        &mut self,
        name: &str,
        export: &str,
        args: &[u8],
        timeout: Duration,
    ) -> Result<Option<Vec<u8>>, Failure> {
        match self.handle.call(name, args, timeout) {
            Ok(Response::Returned(b)) => Ok(Some(b)),
            Ok(Response::Failed(m)) => {
                // The plugin could not run it (no such export, bad
                // arguments): logged, not fatal; optional exports are
                // optional.
                self.shared
                    .log
                    .host(&format!("{export}: {}", crate::sanitize::line(&m, 256)));
                Ok(None)
            }
            Err(e) => Err(self.failure(export, e)),
        }
    }

    fn guest_result(
        &mut self,
        export: &str,
        b: Option<Vec<u8>>,
    ) -> Result<Option<String>, Failure> {
        let Some(b) = b else {
            return Ok(Some(format!("{export} is not implemented by the plugin")));
        };
        match GuestResult::from_bytes(&b) {
            Ok(r) => Ok(r.err().map(|m| crate::sanitize::line(&m, 256))),
            Err(e) => Err(self.failure(export, CallError::Malformed(e.to_string()))),
        }
    }

    /// Decodes an optional export's result; `None` when not provided.
    fn decode<T: Value>(&mut self, export: &str, b: Option<Vec<u8>>) -> Result<Option<T>, Failure> {
        match b {
            None => Ok(None),
            Some(b) => T::from_bytes(&b)
                .map(Some)
                .map_err(|e| self.failure(export, CallError::Malformed(e.to_string()))),
        }
    }

    fn unit(&mut self, export: &str, b: Option<Vec<u8>>) -> Result<(), Failure> {
        match b {
            Some(b) if !b.is_empty() => {
                Err(self.failure(export, CallError::Malformed("unexpected result".into())))
            }
            _ => Ok(()),
        }
    }
}

impl Guest for ServiceGuest {
    fn run_call(&mut self, call: &Call) -> Result<Option<String>, Failure> {
        match call {
            Call::Action {
                name,
                argument,
                context,
            } => {
                let ctx = ActionContext {
                    window: context.window.map(|w| w.0),
                    pane: context.pane.map(|p| p.0),
                };
                let args = (name.clone(), argument.clone(), ctx).to_bytes();
                let r = self.call(
                    names::GUEST_RUN_ACTION,
                    "run-action",
                    &args,
                    SERVICE_CALL_TIMEOUT,
                )?;
                self.guest_result("run-action", r)
            }
            Call::Timer(id) => {
                let r = self.call(
                    names::GUEST_ON_TIMER,
                    "on-timer",
                    &(*id,).to_bytes(),
                    SERVICE_CALL_TIMEOUT,
                )?;
                self.unit("on-timer", r).map(|()| None)
            }
            Call::Ui(e, handle) => {
                let Some(ev) = crate::worker::ui_event(e.clone(), *handle) else {
                    return Ok(None);
                };
                let r = self.call(
                    names::GUEST_ON_UI,
                    "on-ui",
                    &(ev,).to_bytes(),
                    SERVICE_CALL_TIMEOUT,
                )?;
                self.unit("on-ui", r).map(|()| None)
            }
            Call::Uri(uri) => {
                let r = self.call(
                    names::LINKS_ON_URI,
                    "on-uri",
                    &(uri.clone(),).to_bytes(),
                    SERVICE_CALL_TIMEOUT,
                )?;
                match r {
                    // A plugin without the optional export ignores links.
                    None => Ok(None),
                    some => self.guest_result("on-uri", some),
                }
            }
            // API 1.1 calls run through `guest_ext::run_ext`, views
            // through `view_calls::run`.
            Call::Hook(_)
            | Call::Channel(_)
            | Call::NotifyValidate { .. }
            | Call::NotifyDeliver { .. }
            | Call::View { .. } => Ok(None),
        }
    }

    // API 1.1 exports (remote-sessions spec 16.2): a service that does not
    // implement one answers `failed`, which means "not provided"
    // (`plugin_rpc::remote::names::GUEST_1_1`).

    fn on_hook(&mut self, call: &rr::HookCall) -> Result<Option<rr::HookReply>, Failure> {
        let r = self.call(
            rr::names::ON_HOOK,
            "on-hook",
            &(call.clone(),).to_bytes(),
            SERVICE_CALL_TIMEOUT,
        )?;
        self.decode("on-hook", r)
    }

    fn on_channel(&mut self, event: &rr::ChannelEvent) -> Result<bool, Failure> {
        // Mobile spec 18.3: a channel a client opened is preceded by its
        // admin flag. A plugin built before `channels2-guest` answers
        // `failed` (logged once, then not asked again) and opens the
        // channel as before.
        if let rr::ChannelEvent::Opened(o) = event
            && !self.no_peer
        {
            let admin = lock(&self.shared.ext.channels)
                .get(&o.chan)
                .filter(|c| !c.opened_here)
                .map(|c| c.admin);
            if let Some(admin) = admin {
                let peer = rr::ChannelPeer {
                    chan: o.chan,
                    admin,
                };
                let r = self.call(
                    rr::names::ON_CHANNEL_PEER,
                    "on-channel-peer",
                    &(peer,).to_bytes(),
                    SERVICE_CALL_TIMEOUT,
                )?;
                match r {
                    None => self.no_peer = true,
                    some => self.unit("on-channel-peer", some)?,
                }
            }
        }
        let r = self.call(
            rr::names::ON_CHANNEL,
            "on-channel",
            &(event.clone(),).to_bytes(),
            SERVICE_CALL_TIMEOUT,
        )?;
        let had = r.is_some();
        self.unit("on-channel", r).map(|()| had)
    }

    fn on_bus_events(&mut self, batch: &[rr::BusEvent], dropped: u64) -> Result<bool, Failure> {
        let r = self.call(
            rr::names::ON_BUS_EVENTS,
            "on-bus-events",
            &(batch.to_vec(), dropped).to_bytes(),
            SERVICE_CALL_TIMEOUT,
        )?;
        let had = r.is_some();
        self.unit("on-bus-events", r).map(|()| had)
    }

    fn on_terminal_events(&mut self, batch: &[rr::TerminalEvent]) -> Result<bool, Failure> {
        let r = self.call(
            rr::names::ON_TERMINAL_EVENTS,
            "on-terminal-events",
            &(batch.to_vec(),).to_bytes(),
            SERVICE_CALL_TIMEOUT,
        )?;
        let had = r.is_some();
        self.unit("on-terminal-events", r).map(|()| had)
    }

    fn on_capture_events(
        &mut self,
        batch: &[crabitty_plugin_rpc::capture::CaptureEvent],
    ) -> Result<bool, Failure> {
        let r = self.call(
            crabitty_plugin_rpc::capture::names::ON_CAPTURE_EVENTS,
            "on-capture-events",
            &(batch.to_vec(),).to_bytes(),
            SERVICE_CALL_TIMEOUT,
        )?;
        let had = r.is_some();
        self.unit("on-capture-events", r).map(|()| had)
    }

    // API 1.6 (`plugin_rpc::hosts::names::GUEST`): `failed` means "not
    // provided".
    fn on_pane_via(
        &mut self,
        vias: &[crabitty_plugin_rpc::hosts::PaneVia],
    ) -> Result<bool, Failure> {
        let r = self.call(
            crabitty_plugin_rpc::hosts::names::ON_PANE_VIA,
            "on-pane-via",
            &(vias.to_vec(),).to_bytes(),
            SERVICE_CALL_TIMEOUT,
        )?;
        let had = r.is_some();
        self.unit("on-pane-via", r).map(|()| had)
    }

    fn on_ssh_marks_failed(&mut self, pane: u64, alias: &str) -> Result<bool, Failure> {
        let r = self.call(
            crabitty_plugin_rpc::hosts::names::ON_SSH_MARKS_FAILED,
            "on-ssh-marks-failed",
            &(pane, alias.to_owned()).to_bytes(),
            SERVICE_CALL_TIMEOUT,
        )?;
        let had = r.is_some();
        self.unit("on-ssh-marks-failed", r).map(|()| had)
    }

    // API 1.3 (`plugin_rpc::views::names::GUEST`): `failed` means the
    // plugin does not answer views.
    fn view_call(
        &mut self,
        view: &str,
        request: &crabitty_core::views::ViewRequest,
    ) -> Result<Option<crabitty_core::views::ViewAnswer>, Failure> {
        let export = crate::view_calls::export_name(request);
        let (name, args) = crate::view_calls::service_call(view, request);
        let Some(b) = self.call(name, export, &args, SERVICE_CALL_TIMEOUT)? else {
            return Ok(None);
        };
        let mut answer = crate::view_calls::service_answer(request, &b)
            .map_err(|e| self.failure(export, CallError::Malformed(e.to_string())))?;
        // API 1.6: which hit a first page selects, asked right after it
        // (nothing else is asked of the plugin in between).
        if let (
            crabitty_core::views::ViewRequest::Search {
                query, next: None, ..
            },
            Some(crabitty_core::views::ViewAnswer::Hits(Ok(hits))),
        ) = (request, answer.as_mut())
            && !self.no_selected
        {
            let args: crabitty_plugin_rpc::hosts::SelectedAtFirstArgs =
                (view.to_owned(), query.clone());
            let r = self.call(
                crabitty_plugin_rpc::hosts::names::SELECTED_AT_FIRST,
                "selected-at-first",
                &args.to_bytes(),
                SERVICE_CALL_TIMEOUT,
            )?;
            match self.decode::<crabitty_plugin_rpc::hosts::SelectedAtFirstResult>(
                "selected-at-first",
                r,
            )? {
                None => self.no_selected = true,
                Some(i) => hits.selected = i.map(|i| i as usize),
            }
        }
        Ok(answer)
    }

    fn notify_validate(
        &mut self,
        kind: &str,
        options: &str,
    ) -> Result<Option<Result<(), String>>, Failure> {
        let r = self.call(
            rr::names::NOTIFY_VALIDATE,
            "validate",
            &(kind.to_owned(), options.to_owned()).to_bytes(),
            SERVICE_CALL_TIMEOUT,
        )?;
        let r: Option<rr::NotifyValidateResult> = self.decode("validate", r)?;
        Ok(r.map(|r| r.map_err(|m| crate::sanitize::line(&m, 1024))))
    }

    fn notify_deliver(
        &mut self,
        delivery: &rr::Delivery,
    ) -> Result<Option<Result<rr::Delivered, rr::DeliveryError>>, Failure> {
        let r = self.call(
            rr::names::NOTIFY_DELIVER,
            "deliver",
            &(delivery.clone(),).to_bytes(),
            crate::worker::NOTIFY_DEADLINE,
        )?;
        self.decode("deliver", r)
    }

    fn on_events(&mut self, list: &[ev::Event]) -> Result<(), Failure> {
        let args = (list.to_vec(),).to_bytes();
        let r = self.call(
            names::GUEST_ON_EVENTS,
            "on-events",
            &args,
            SERVICE_CALL_TIMEOUT,
        )?;
        self.unit("on-events", r)
    }

    fn stop(&mut self, save_state: bool, quitting: bool) -> Option<Vec<u8>> {
        let mut state = None;
        if save_state
            && let Ok(Response::Returned(b)) =
                self.handle
                    .call(names::GUEST_SAVE_STATE, &[], LIFECYCLE_TIMEOUT)
        {
            state = Option::<Bytes>::from_bytes(&b)
                .ok()
                .flatten()
                .map(|b| b.0)
                .filter(|s| s.len() <= MAX_SAVED_STATE);
        }
        // `deactivate` means the plugin is being switched off or reloaded.
        // When the application quits, the process gets the shutdown
        // message alone.
        if !quitting {
            let _ = self
                .handle
                .call(names::GUEST_DEACTIVATE, &[], LIFECYCLE_TIMEOUT);
        }
        let _ = self.handle.shutdown();
        state
    }
}

fn launch(spec: &ServiceSpec) -> Result<ServiceHandle, Failure> {
    let sh = &spec.shared;
    let o = &spec.options;
    let tool = o.tool.clone().ok_or_else(|| {
        Failure::ActivateFailed(format!(
            "the plugin tool ({}) was not found next to the application",
            crabitty_brand::PLUGIN_TOOL_BINARY_NAME
        ))
    })?;
    let data = sh.env.data_dir(&sh.manifest.id);
    // What a plugin keeps (for the bundled audit log, the commands run) is
    // the account's own: on Unix the folder is 0700, also when it existed.
    #[cfg(unix)]
    let made = {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&data)
            .and_then(|()| std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)))
    };
    #[cfg(not(unix))]
    let made = std::fs::create_dir_all(&data);
    made.map_err(|e| Failure::ActivateFailed(format!("its data directory: {e}")))?;
    let plan = LaunchPlan {
        program: spec.program.clone(),
        read_exec: vec![spec.dir.clone()],
        read_write: vec![data],
        memory: SERVICE_MEMORY,
        deny_network: true,
        plugin_id: sh.id.clone(),
        launcher: tool.clone(),
        require_strong_sandbox: sh.trust.is_untrusted(),
        lpac: false,
    };
    let mut cfg = BrokerConfig::new(
        &sh.id,
        sh.trust,
        sh.grants.granted().to_vec(),
        &sh.env.layout,
        Arc::new(LogAudit(sh.env.services.capability_log.clone())),
    );
    cfg.net_call = sh.ext.net_call.clone();
    if let Some(h) = &o.home {
        cfg.home = h.clone();
    }
    if let Some(d) = &o.program_dirs {
        cfg.program_dirs = d.clone();
    }
    if let Some(r) = &o.runtime_dir {
        cfg.runtime_dir = Some(r.clone());
    }
    if !o.agent {
        cfg.agent_socket = None;
    }
    if cfg!(unix) {
        cfg.askpass = Some(tool);
        cfg.askpass_ui = Some(Arc::new(PromptAskpass { shared: sh.clone() }));
    }
    let ctx = ServiceContext {
        broker: Some(Arc::new(Broker::new(cfg))),
        host_calls: Some(Arc::new(ServiceHostCalls::new(sh.clone()))),
        log: Arc::new(ServiceLog::mirrored(sh.log.clone())),
        timing: o.timing,
        on_failure: {
            let tx = std::sync::Mutex::new(spec.tx.clone());
            Some(Arc::new(move |f: Failure| {
                let _ = lock(&tx).send(WorkerMsg::Died(f));
            }))
        },
    };
    launch_with(&plan, &sh.grants.granted_strings(), ctx).map_err(|e| match e {
        ServiceError::SandboxUnavailable => Failure::ActivateFailed(sandbox_missing().into()),
        other => Failure::ActivateFailed(other.to_string()),
    })
}

/// Why a plugin did not start when the launcher could not close its box.
fn sandbox_missing() -> &'static str {
    if cfg!(target_os = "macos") {
        "needs the macOS sandbox, which could not be applied, so the plugin was not started"
    } else {
        "needs an OS sandbox this system does not provide (Landlock)"
    }
}

fn run(spec: ServiceSpec, rx: Receiver<WorkerMsg>) {
    let t0 = Instant::now();
    let report = |e| report_to(&spec.shared, spec.generation, e);
    let handle = match launch(&spec) {
        Ok(h) => h,
        Err(f) => {
            spec.shared.log.host(&f.message());
            report(WorkerEvent::Failed(f));
            return;
        }
    };
    let mut guest = ServiceGuest {
        handle,
        shared: spec.shared.clone(),
        no_peer: false,
        no_selected: false,
    };
    let info = Activation {
        reason: spec.reason.clone(),
        api_version: crabitty_plugin_api::API_VERSION.to_owned(),
        host_version: env!("CARGO_PKG_VERSION").to_owned(),
        granted: spec.shared.grants.granted_strings(),
        restored_state: spec.restored.clone().map(Bytes),
    };
    let activated = match guest.call(
        names::GUEST_ACTIVATE,
        "activate",
        &(info,).to_bytes(),
        LIFECYCLE_TIMEOUT,
    ) {
        Ok(r) => match guest.guest_result("activate", r) {
            Ok(None) => Ok(()),
            Ok(Some(m)) => Err(Failure::ActivateFailed(m)),
            Err(f) => Err(f),
        },
        Err(f) => Err(f),
    };
    if let Err(f) = activated {
        let f = match f {
            Failure::Service(m) | Failure::Trap(m) => Failure::ActivateFailed(m),
            other => other,
        };
        let _ = guest.handle.shutdown();
        report(WorkerEvent::Failed(f));
        return;
    }
    let us = t0.elapsed().as_micros() as u64;
    spec.shared.log.host(&format!(
        "service started (sdk {}, pid {})",
        crate::sanitize::line(guest.handle.sdk(), 64),
        guest.handle.pid()
    ));
    report(WorkerEvent::Activated { us });
    serve(&spec.shared, spec.generation, &mut guest, &rx);
}
