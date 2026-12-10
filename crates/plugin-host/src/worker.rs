//! One worker thread per active component plugin (spec 3.1, 4.6, 4.7):
//! it owns the plugin's `Store`, runs its calls one at a time under the
//! epoch deadline, delivers its event batches, and reports to the host
//! thread. A trap, timeout or limit ends this instance only.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_core::plugins::{Invocation, UiEvent};
use wasmtime::component::Linker;
use wasmtime::{Store, UpdateDeadline};

use crate::activation::Failure;
use crate::aot::{AotCache, AotError, AotKey};
use crate::bindings::plugin::crabitty::plugin::{events as ev, ui};
use crate::bindings::plugin::exports::crabitty::plugin::{
    capture_guest, capture2_guest, channels_guest, events2_guest, guest, hooks_guest, links,
    notify_channel, terminal2_guest, terminal3_guest, views_guest, views2_guest, windows_guest,
};
use crate::ctx::PluginCtx;
use crate::env::{PluginShared, lock};
use crate::events::{BATCH_INTERVAL, bit, kinds};
use crate::hostloop::HostMsg;
use crate::limits::LimitHit;
use crate::runtime::{EpochTicker, LIFECYCLE_TIMEOUT, ticks};
use crate::seams::Compiler;
use crabitty_plugin_rpc::remote as rr;

/// Largest state handed over by `save-state`.
pub const MAX_SAVED_STATE: usize = 1 << 20;

/// A call into the plugin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Call {
    /// `run-action` (action name of this plugin).
    Action {
        /// Name.
        name: String,
        /// Argument.
        argument: Option<String>,
        /// Where from.
        context: Invocation,
    },
    /// `on-timer`.
    Timer(u64),
    /// `on-ui`.
    Ui(UiEvent, Option<u64>),
    /// `links.on-uri` (the optional export; a plugin without it ignores
    /// the link).
    Uri(String),
    /// `hooks-guest.on-hook` (API 1.1; the call is registered in
    /// `ext.hooks` until answered).
    Hook(rr::HookCall),
    /// `channels-guest.on-channel` (API 1.1).
    Channel(rr::ChannelEvent),
    /// `notify-channel.validate` (API 1.1).
    NotifyValidate {
        /// Kind.
        kind: String,
        /// Options.
        options: String,
        /// The answer (`Err` with a message; the export missing is an
        /// error too).
        reply: Reply<Result<(), String>>,
    },
    /// `notify-channel.deliver` (API 1.1), with the channel's
    /// `allow_private` host for the network broker during the call.
    NotifyDeliver {
        /// The delivery.
        delivery: rr::Delivery,
        /// The channel's `allow_private` host and its own endpoint for
        /// the network broker during this call
        /// (`NotifyDelivery::allow_private_host`, `endpoint_grant`;
        /// boxed: `Call` travels in every `WorkerEvent::Done`).
        net: Box<crate::net::CallNet>,
        /// The answer.
        reply: Reply<Result<rr::Delivered, rr::DeliveryError>>,
    },
    /// `views-guest` (API 1.3): a window's request for one of the plugin's
    /// views, answered with [`WorkerEvent::View`] instead of `Done`.
    View {
        /// View.
        view: String,
        /// The request's id.
        id: u64,
        /// What it asks.
        request: crabitty_core::views::ViewRequest,
    },
}

/// A one-shot answer channel carried in a [`Call`] (compared by identity).
#[derive(Clone)]
pub struct Reply<T>(Arc<Mutex<Option<std::sync::mpsc::Sender<T>>>>);

impl<T> Reply<T> {
    /// Wraps a sender.
    pub fn new(tx: std::sync::mpsc::Sender<T>) -> Self {
        Self(Arc::new(Mutex::new(Some(tx))))
    }

    /// Sends the answer (once; later sends do nothing).
    pub fn send(&self, v: T) {
        if let Some(tx) = lock(&self.0).take() {
            let _ = tx.send(v);
        }
    }
}

impl<T> std::fmt::Debug for Reply<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Reply")
    }
}

impl<T> PartialEq for Reply<T> {
    fn eq(&self, o: &Self) -> bool {
        Arc::ptr_eq(&self.0, &o.0)
    }
}

impl<T> Eq for Reply<T> {}

/// Messages to a worker.
#[derive(Debug)]
pub enum WorkerMsg {
    /// Run a call.
    Call(Call),
    /// Events are queued.
    Events,
    /// Deactivate and end (optionally after `save-state`).
    Stop {
        /// Call `save-state` first (developer-mode reload).
        save_state: bool,
        /// The application is quitting. A service process is then told to
        /// shut down without `deactivate`, so it can tell a quit from
        /// being switched off.
        quitting: bool,
    },
    /// The instance died on its own (a service process exited or broke
    /// the protocol; the supervisor reports it).
    Died(Failure),
}

/// What a worker reports.
#[derive(Debug)]
pub enum WorkerEvent {
    /// `activate` returned `Ok` (load + link + instantiate + activate, µs).
    Activated {
        /// Microseconds.
        us: u64,
    },
    /// The instance ended badly.
    Failed(Failure),
    /// A call finished.
    Done {
        /// The call.
        call: Call,
        /// `run-action` returned an error (shown as a banner).
        error: Option<String>,
    },
    /// The instance ended after `Stop` (with the saved state).
    Stopped(Option<Vec<u8>>),
    /// A [`Call::View`] finished: its answer (`None` for `Closed`).
    View {
        /// The request's id.
        id: u64,
        /// The answer, as the plugin gave it.
        answer: Option<crabitty_core::views::ViewAnswer>,
    },
}

/// A linked component: ready to instantiate, with the indices of its
/// `guest` exports (checked against API v1 when linked).
#[derive(Clone)]
pub struct Linked {
    pre: wasmtime::component::InstancePre<PluginCtx>,
    guest: guest::GuestIndices,
    /// The optional `links` export (absent in components built before it
    /// existed or without `onUri` events).
    links: Option<links::GuestIndices>,
    /// The optional API 1.1 exports, each looked up on its own: a 1.0
    /// component has none of them and loads unchanged.
    ext: ExtIndices,
}

/// Indices of the API 1.1 exports a component has.
#[derive(Clone, Default)]
struct ExtIndices {
    events2: Option<events2_guest::GuestIndices>,
    hooks: Option<hooks_guest::GuestIndices>,
    channels: Option<channels_guest::GuestIndices>,
    notify: Option<notify_channel::GuestIndices>,
    terminal2: Option<terminal2_guest::GuestIndices>,
    /// API 1.2.
    windows: Option<windows_guest::GuestIndices>,
    /// API 1.3.
    capture: Option<capture_guest::GuestIndices>,
    views: Option<views_guest::GuestIndices>,
    /// API 1.6.
    capture2: Option<capture2_guest::GuestIndices>,
    terminal3: Option<terminal3_guest::GuestIndices>,
    views2: Option<views2_guest::GuestIndices>,
}

/// The API 1.1 exports of one instance.
#[derive(Default)]
pub struct ExtExports {
    events2: Option<events2_guest::Guest>,
    hooks: Option<hooks_guest::Guest>,
    channels: Option<channels_guest::Guest>,
    notify: Option<notify_channel::Guest>,
    terminal2: Option<terminal2_guest::Guest>,
    /// API 1.2.
    windows: Option<windows_guest::Guest>,
    /// API 1.3.
    capture: Option<capture_guest::Guest>,
    views: Option<views_guest::Guest>,
    /// API 1.6.
    capture2: Option<capture2_guest::Guest>,
    terminal3: Option<terminal3_guest::Guest>,
    views2: Option<views2_guest::Guest>,
}

impl ExtExports {
    /// Which 1.1 exports are present: (events2, hooks, channels, notify,
    /// terminal2).
    pub fn present(&self) -> [bool; 5] {
        [
            self.events2.is_some(),
            self.hooks.is_some(),
            self.channels.is_some(),
            self.notify.is_some(),
            self.terminal2.is_some(),
        ]
    }
}

impl Linked {
    /// Checks the component's `guest` export (and finds `links` if it
    /// has one).
    pub fn new(pre: wasmtime::component::InstancePre<PluginCtx>) -> wasmtime::Result<Self> {
        let guest = guest::GuestIndices::new(&pre)?;
        let links = links::GuestIndices::new(&pre).ok();
        let ext = ExtIndices {
            events2: events2_guest::GuestIndices::new(&pre).ok(),
            hooks: hooks_guest::GuestIndices::new(&pre).ok(),
            channels: channels_guest::GuestIndices::new(&pre).ok(),
            notify: notify_channel::GuestIndices::new(&pre).ok(),
            terminal2: terminal2_guest::GuestIndices::new(&pre).ok(),
            windows: windows_guest::GuestIndices::new(&pre).ok(),
            capture: capture_guest::GuestIndices::new(&pre).ok(),
            views: views_guest::GuestIndices::new(&pre).ok(),
            capture2: capture2_guest::GuestIndices::new(&pre).ok(),
            terminal3: terminal3_guest::GuestIndices::new(&pre).ok(),
            views2: views2_guest::GuestIndices::new(&pre).ok(),
        };
        Ok(Self {
            pre,
            guest,
            links,
            ext,
        })
    }

    /// Instantiates into `store` and returns its `guest` exports.
    pub fn instantiate(&self, store: &mut Store<PluginCtx>) -> wasmtime::Result<guest::Guest> {
        Ok(self.instantiate_all(store)?.0)
    }

    /// Instantiates into `store` and returns its `guest` exports and its
    /// `links` export, if it has one.
    pub fn instantiate_all(
        &self,
        store: &mut Store<PluginCtx>,
    ) -> wasmtime::Result<(guest::Guest, Option<links::Guest>)> {
        let (g, l, _) = self.instantiate_ext(store)?;
        Ok((g, l))
    }

    /// [`instantiate_all`](Self::instantiate_all) plus the API 1.1
    /// exports the component has.
    pub fn instantiate_ext(
        &self,
        store: &mut Store<PluginCtx>,
    ) -> wasmtime::Result<(guest::Guest, Option<links::Guest>, ExtExports)> {
        let instance = self.pre.instantiate(&mut *store)?;
        let g = self.guest.load(&mut *store, &instance)?;
        let l = match &self.links {
            Some(i) => i.load(&mut *store, &instance).ok(),
            None => None,
        };
        let x = &self.ext;
        let ext = ExtExports {
            events2: x
                .events2
                .as_ref()
                .and_then(|i| i.load(&mut *store, &instance).ok()),
            hooks: x
                .hooks
                .as_ref()
                .and_then(|i| i.load(&mut *store, &instance).ok()),
            channels: x
                .channels
                .as_ref()
                .and_then(|i| i.load(&mut *store, &instance).ok()),
            notify: x
                .notify
                .as_ref()
                .and_then(|i| i.load(&mut *store, &instance).ok()),
            terminal2: x
                .terminal2
                .as_ref()
                .and_then(|i| i.load(&mut *store, &instance).ok()),
            windows: x
                .windows
                .as_ref()
                .and_then(|i| i.load(&mut *store, &instance).ok()),
            capture: x
                .capture
                .as_ref()
                .and_then(|i| i.load(&mut *store, &instance).ok()),
            views: x
                .views
                .as_ref()
                .and_then(|i| i.load(&mut *store, &instance).ok()),
            capture2: x
                .capture2
                .as_ref()
                .and_then(|i| i.load(&mut *store, &instance).ok()),
            terminal3: x
                .terminal3
                .as_ref()
                .and_then(|i| i.load(&mut *store, &instance).ok()),
            views2: x
                .views2
                .as_ref()
                .and_then(|i| i.load(&mut *store, &instance).ok()),
        };
        Ok((g, l, ext))
    }
}

/// Compiled components ready to instantiate, by component hash (spec 4.5:
/// `instantiate_pre` cached per component).
pub type PreCache = Arc<Mutex<HashMap<[u8; 32], Linked>>>;

/// Everything a worker needs.
pub struct Spec {
    /// The instance's shared state.
    pub shared: Arc<PluginShared>,
    /// Engine.
    pub engine: wasmtime::Engine,
    /// Linker.
    pub linker: Arc<Linker<PluginCtx>>,
    /// Ticker.
    pub ticker: Arc<EpochTicker>,
    /// The component file.
    pub component: PathBuf,
    /// Its hash recorded at install.
    pub sha256: [u8; 32],
    /// AOT cache.
    pub aot: AotCache,
    /// Compiler.
    pub compiler: Arc<dyn Compiler>,
    /// Compiled components.
    pub pre: PreCache,
    /// Activation reason.
    pub reason: String,
    /// State from `save-state` (developer reload).
    pub restored: Option<Vec<u8>>,
    /// Instance generation (stale reports are ignored).
    pub generation: u64,
}

/// Loads (compiling on a cache miss) and links a component (spec 4.3).
pub fn prepare(spec: &Spec) -> Result<Linked, Failure> {
    if let Some(p) = lock(&spec.pre).get(&spec.sha256) {
        return Ok(p.clone());
    }
    let key = AotKey {
        component: spec.sha256,
        fingerprint: crate::runtime::fingerprint(),
    };
    let component = match spec.aot.load(&spec.engine, &key) {
        Ok(c) => c,
        Err(AotError::Missing | AotError::Corrupt | AotError::Incompatible(_)) => {
            compile(spec, &key)?;
            spec.aot.load(&spec.engine, &key).map_err(|e| {
                Failure::ActivateFailed(format!("compiled component does not load: {e:?}"))
            })?
        }
        Err(AotError::Io(e)) => return Err(Failure::ActivateFailed(format!("AOT cache: {e}"))),
    };
    let pre = spec
        .linker
        .instantiate_pre(&component)
        .map_err(|e| link_error(&e))?;
    let pre = Linked::new(pre).map_err(|e| {
        Failure::ActivateFailed(format!("does not export the plugin interface: {e}"))
    })?;
    lock(&spec.pre).insert(spec.sha256, pre.clone());
    Ok(pre)
}

fn compile(spec: &Spec, key: &AotKey) -> Result<(), Failure> {
    // Integrity rule 3 (spec 4.3): the component must be the one the
    // installer recorded.
    let bytes = std::fs::read(&spec.component)
        .map_err(|e| Failure::ActivateFailed(format!("cannot read the component: {e}")))?;
    if crate::aot::sha256(&bytes) != spec.sha256 {
        return Err(Failure::ActivateFailed(
            "the component changed since it was installed".into(),
        ));
    }
    std::fs::create_dir_all(spec.aot.dir())
        .map_err(|e| Failure::ActivateFailed(format!("AOT cache: {e}")))?;
    let out = spec.aot.artefact(key);
    spec.shared.log.host("compiling the component");
    // The host thread shows "Starting <plugin>…" if this takes a while
    // (spec 4.3).
    let compiling = |on: bool| {
        let _ = spec.shared.env.tx.send(HostMsg::Compiling {
            plugin: spec.shared.id.clone(),
            generation: spec.generation,
            on,
        });
    };
    compiling(true);
    let r = spec.compiler.compile(&spec.component, &out);
    compiling(false);
    r.map_err(Failure::ActivateFailed)?;
    spec.aot
        .seal(key)
        .map_err(|e| Failure::ActivateFailed(format!("AOT cache: {e:?}")))
}

/// The user-facing reason a component does not link.
fn link_error(e: &wasmtime::Error) -> Failure {
    let msg = format!("{e:?}");
    if msg.contains("wasi:sockets") || msg.contains("wasi:http") {
        Failure::ActivateFailed(
            "needs network access, which plugins only get through the net interface".into(),
        )
    } else {
        Failure::ActivateFailed(format!(
            "needs an interface this version does not provide: {}",
            first_line(&e.to_string())
        ))
    }
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").chars().take(300).collect()
}

/// Classifies a failed call.
fn classify(err: &wasmtime::Error, ctx: &PluginCtx, export: &str) -> Failure {
    if ctx.timed_out {
        return Failure::Timeout {
            export: export.to_owned(),
        };
    }
    if let Some(hit) = ctx.limiter.hit {
        return Failure::Limit(match hit {
            LimitHit::Memory => format!("memory limit of {} MiB reached", ctx.limiter.memory >> 20),
            LimitHit::Table => "table limit reached".into(),
        });
    }
    if let Some(exit) = err.downcast_ref::<crate::wasi::ExitCalled>() {
        return Failure::Trap(exit.to_string());
    }
    if let Some(t) = err.downcast_ref::<wasmtime::Trap>() {
        return Failure::Trap(t.to_string());
    }
    Failure::Trap(first_line(&err.to_string()))
}

struct Instance {
    store: Store<PluginCtx>,
    plugin: guest::Guest,
    links: Option<links::Guest>,
    ext: ExtExports,
    ticker: Arc<EpochTicker>,
}

impl Instance {
    /// Runs `f` under a deadline of `timeout`; classifies a failure.
    fn call<T>(
        &mut self,
        export: &str,
        timeout: Duration,
        f: impl FnOnce(&mut Store<PluginCtx>, &guest::Guest) -> wasmtime::Result<T>,
    ) -> Result<T, Failure> {
        let _tick = self.ticker.enter();
        {
            let d = self.store.data_mut();
            d.deadline = Instant::now() + timeout;
            d.timed_out = false;
            d.limiter.hit = None;
        }
        self.store.set_epoch_deadline(ticks(timeout));
        let r = f(&mut self.store, &self.plugin);
        r.map_err(|e| {
            let failure = classify(&e, self.store.data(), export);
            let log = &self.store.data().shared.log;
            log.host(&format!("{export}: {}", failure.message()));
            log.host(&first_line(&format!("{e:?}")));
            failure
        })
    }
}

fn new_store(spec: &Spec) -> Store<PluginCtx> {
    let mut store = Store::new(&spec.engine, PluginCtx::new(spec.shared.clone()));
    store.limiter(|c| &mut c.limiter);
    store.epoch_deadline_callback(|mut ctx| {
        let d = ctx.data_mut();
        let now = Instant::now();
        if now >= d.deadline {
            d.timed_out = true;
            return Err(wasmtime::Trap::Interrupt.into());
        }
        Ok(UpdateDeadline::Continue(ticks(d.deadline - now)))
    });
    store
}

fn activate(spec: &Spec) -> Result<Instance, Failure> {
    let pre = prepare(spec)?;
    let mut store = new_store(spec);
    let _tick = spec.ticker.enter();
    store.data_mut().deadline = Instant::now() + LIFECYCLE_TIMEOUT;
    store.set_epoch_deadline(ticks(LIFECYCLE_TIMEOUT));
    let (plugin, links, ext) = pre.instantiate_ext(&mut store).map_err(|e| {
        let f = classify(&e, store.data(), "instantiate");
        match f {
            Failure::Trap(m) => Failure::ActivateFailed(m),
            other => other,
        }
    })?;
    drop(_tick);
    let mut inst = Instance {
        store,
        plugin,
        links,
        ext,
        ticker: spec.ticker.clone(),
    };
    let info = guest::Activation {
        reason: spec.reason.clone(),
        api_version: crabitty_plugin_api::API_VERSION.to_owned(),
        host_version: env!("CARGO_PKG_VERSION").to_owned(),
        granted: spec.shared.grants.granted_strings(),
        restored_state: spec.restored.clone(),
    };
    let r = inst.call("activate", LIFECYCLE_TIMEOUT, |s, p| {
        p.call_activate(s, &info)
    })?;
    r.map_err(|m| Failure::ActivateFailed(crate::sanitize::line(&m, 256)))?;
    Ok(inst)
}

pub(crate) fn ui_event(e: UiEvent, file_handle: Option<u64>) -> Option<ui::UiEvent> {
    Some(match e {
        UiEvent::Confirmed(p, yes) => ui::UiEvent::Confirmed((p, yes)),
        UiEvent::Text(p, t) => ui::UiEvent::Text((p, t)),
        UiEvent::Picked(p, id) => ui::UiEvent::Picked((p, id)),
        UiEvent::Cancelled(p) => ui::UiEvent::Cancelled(p),
        UiEvent::Button { panel, button } => ui::UiEvent::Button((panel, button)),
        UiEvent::Row { panel, row, action } => {
            ui::UiEvent::Row(ui::RowEvent { panel, row, action })
        }
        UiEvent::Submitted {
            panel,
            button,
            values,
        } => ui::UiEvent::Submitted(ui::FormEvent {
            panel,
            button,
            values,
        }),
        UiEvent::PanelClosed(p) => ui::UiEvent::PanelClosed(p),
        UiEvent::FileChosen(p, _) => ui::UiEvent::FileChosen((p, file_handle?)),
    })
}

fn run_call(inst: &mut Instance, call: &Call) -> Result<Option<String>, Failure> {
    let timeout = inst.store.data().shared.limits.call_timeout;
    match call {
        Call::Action {
            name,
            argument,
            context,
        } => {
            let ctx = guest::ActionContext {
                window: context.window.map(|w| w.0),
                pane: context.pane.map(|p| p.0),
            };
            let r = inst.call("run-action", timeout, |s, p| {
                p.call_run_action(s, name, argument.as_deref(), ctx)
            })?;
            Ok(r.err().map(|m| crate::sanitize::line(&m, 256)))
        }
        Call::Timer(id) => {
            inst.call("on-timer", timeout, |s, p| p.call_on_timer(s, *id))?;
            Ok(None)
        }
        Call::Ui(e, handle) => {
            if let Some(ev) = ui_event(e.clone(), *handle) {
                inst.call("on-ui", timeout, |s, p| p.call_on_ui(s, &ev))?;
            }
            Ok(None)
        }
        Call::Uri(uri) => {
            let Some(l) = inst.links.clone() else {
                inst.store
                    .data()
                    .shared
                    .log
                    .host("a link was opened, but the plugin does not export links.on-uri");
                return Ok(None);
            };
            let r = inst.call("on-uri", timeout, move |s, _| l.call_on_uri(s, uri))?;
            Ok(r.err().map(|m| crate::sanitize::line(&m, 256)))
        }
        // API 1.1 calls run through `guest_ext::run_ext`, views through
        // `view_calls::run`.
        Call::Hook(_)
        | Call::Channel(_)
        | Call::NotifyValidate { .. }
        | Call::NotifyDeliver { .. }
        | Call::View { .. } => Ok(None),
    }
}

/// Takes the next batch of queued events for `on-events` (a `lost` event
/// first when events were dropped), recording one capability-log line per
/// high-risk kind delivered and lighting the indicator. `None` when
/// nothing is queued.
pub(crate) fn take_batch(shared: &PluginShared) -> Option<Vec<ev::Event>> {
    shared.nudged.store(false, Ordering::Release);
    let batch = lock(&shared.events).take_batch()?;
    let mut list = Vec::with_capacity(batch.events.len() + 1);
    if batch.lost > 0 && shared.ext.detailed_loss() {
        // `terminal2` kind `detailed-loss`: the loss with its reason
        // instead of `events.event.lost`.
        shared
            .ext
            .push_loss(batch.lost_kinds, batch.lost, rr::LossReason::QueueFull);
    } else if batch.lost > 0 {
        list.push(ev::Event::Lost(ev::LostEvents {
            kinds: kinds(batch.lost_kinds),
            count: batch.lost,
        }));
    }
    // One capability-log line per delivered batch and capability.
    let mut seen = 0u8;
    for e in &batch.events {
        let k = match e {
            ev::Event::Output(_) => bit(ev::Kinds::OUTPUT),
            ev::Event::CommandFinished(_) => bit(ev::Kinds::COMMANDS),
            ev::Event::Recorded(_) => bit(ev::Kinds::RECORDING),
            _ => 0,
        };
        seen |= k;
    }
    for (k, cap) in [
        (ev::Kinds::OUTPUT, "scrollback.read"),
        (ev::Kinds::COMMANDS, "terminal.commands"),
        (ev::Kinds::RECORDING, "terminal.record"),
    ] {
        if seen & bit(k) != 0 {
            shared
                .env
                .services
                .capability_log
                .record(&shared.id, cap, "events");
            shared.light_indicator(cap);
        }
    }
    list.extend(batch.events);
    Some(list)
}

/// One running instance as the worker loop drives it: a component in its
/// `Store` ([`Instance`]) or a service process over the RPC
/// ([`crate::service_worker`]).
pub(crate) trait Guest {
    /// Runs one call; `Ok(Some(e))` is an action's error for the banner.
    fn run_call(&mut self, call: &Call) -> Result<Option<String>, Failure>;
    /// `on-events`.
    fn on_events(&mut self, list: &[ev::Event]) -> Result<(), Failure>;
    /// `save-state` (when asked), `deactivate`, then the instance ends.
    fn stop(&mut self, save_state: bool, quitting: bool) -> Option<Vec<u8>>;

    /// `hooks-guest.on-hook`; `None` when the plugin does not export it.
    fn on_hook(&mut self, call: &rr::HookCall) -> Result<Option<rr::HookReply>, Failure> {
        let _ = call;
        Ok(None)
    }

    /// `channels-guest.on-channel`; `false` without the export.
    fn on_channel(&mut self, event: &rr::ChannelEvent) -> Result<bool, Failure> {
        let _ = event;
        Ok(false)
    }

    /// `events2-guest.on-bus-events`; `false` without the export.
    fn on_bus_events(&mut self, batch: &[rr::BusEvent], dropped: u64) -> Result<bool, Failure> {
        let _ = (batch, dropped);
        Ok(false)
    }

    /// `terminal2-guest.on-terminal-events`; `false` without the export.
    fn on_terminal_events(&mut self, batch: &[rr::TerminalEvent]) -> Result<bool, Failure> {
        let _ = batch;
        Ok(false)
    }

    /// `windows-guest.on-window-event` (API 1.2); `false` without the
    /// export.
    fn on_window_event(
        &mut self,
        event: crabitty_core::plugins::windows::WindowEvent,
    ) -> Result<bool, Failure> {
        let _ = event;
        Ok(false)
    }

    /// `capture-guest.on-capture-events` (API 1.3); `false` without the
    /// export.
    fn on_capture_events(
        &mut self,
        batch: &[crabitty_plugin_rpc::capture::CaptureEvent],
    ) -> Result<bool, Failure> {
        let _ = batch;
        Ok(false)
    }

    /// `views-guest` (API 1.3): the answer to `request` for `view`;
    /// `None` without the export, and for `Closed`.
    fn view_call(
        &mut self,
        view: &str,
        request: &crabitty_core::views::ViewRequest,
    ) -> Result<Option<crabitty_core::views::ViewAnswer>, Failure> {
        let _ = (view, request);
        Ok(None)
    }

    /// `capture2-guest.on-pane-via` (API 1.6); `false` without the
    /// export.
    fn on_pane_via(
        &mut self,
        vias: &[crabitty_plugin_rpc::hosts::PaneVia],
    ) -> Result<bool, Failure> {
        let _ = vias;
        Ok(false)
    }

    /// `terminal3-guest.on-ssh-marks-failed` (API 1.6); `false` without
    /// the export.
    fn on_ssh_marks_failed(&mut self, pane: u64, alias: &str) -> Result<bool, Failure> {
        let _ = (pane, alias);
        Ok(false)
    }

    /// `notify-channel.validate`; `None` without the export.
    fn notify_validate(
        &mut self,
        kind: &str,
        options: &str,
    ) -> Result<Option<Result<(), String>>, Failure> {
        let _ = (kind, options);
        Ok(None)
    }

    /// `notify-channel.deliver` (deadline [`NOTIFY_DEADLINE`]); `None`
    /// without the export.
    #[allow(clippy::type_complexity)]
    fn notify_deliver(
        &mut self,
        delivery: &rr::Delivery,
    ) -> Result<Option<Result<rr::Delivered, rr::DeliveryError>>, Failure> {
        let _ = delivery;
        Ok(None)
    }
}

/// Deadline of a `notify-channel` call (remote-sessions spec 14.3).
pub const NOTIFY_DEADLINE: Duration = crabitty_core::plugins::NOTIFY_DEADLINE;

impl Guest for Instance {
    fn run_call(&mut self, call: &Call) -> Result<Option<String>, Failure> {
        run_call(self, call)
    }

    fn on_events(&mut self, list: &[ev::Event]) -> Result<(), Failure> {
        let timeout = self.store.data().shared.limits.call_timeout;
        self.call("on-events", timeout, |s, p| p.call_on_events(s, list))
    }

    fn stop(&mut self, save_state: bool, _quitting: bool) -> Option<Vec<u8>> {
        let mut state = None;
        if save_state {
            state = self
                .call("save-state", LIFECYCLE_TIMEOUT, |s, p| p.call_save_state(s))
                .ok()
                .flatten()
                .filter(|s| s.len() <= MAX_SAVED_STATE);
        }
        let _ = self.call("deactivate", LIFECYCLE_TIMEOUT, |s, p| p.call_deactivate(s));
        state
    }

    fn on_hook(&mut self, call: &rr::HookCall) -> Result<Option<rr::HookReply>, Failure> {
        let Some(g) = self.ext.hooks.clone() else {
            return Ok(None);
        };
        let timeout = self.store.data().shared.limits.call_timeout;
        let c = crate::guest_ext::hook_call(call);
        let r = self.call("on-hook", timeout, move |s, _| g.call_on_hook(s, &c))?;
        Ok(Some(crate::guest_ext::hook_reply(r)))
    }

    fn on_channel(&mut self, event: &rr::ChannelEvent) -> Result<bool, Failure> {
        let Some(g) = self.ext.channels.clone() else {
            return Ok(false);
        };
        let timeout = self.store.data().shared.limits.call_timeout;
        let e = crate::guest_ext::channel_event(event);
        self.call("on-channel", timeout, move |s, _| g.call_on_channel(s, &e))?;
        Ok(true)
    }

    fn on_bus_events(&mut self, batch: &[rr::BusEvent], dropped: u64) -> Result<bool, Failure> {
        let Some(g) = self.ext.events2.clone() else {
            return Ok(false);
        };
        let timeout = self.store.data().shared.limits.call_timeout;
        let b: Vec<_> = batch.iter().map(crate::guest_ext::bus_event).collect();
        self.call("on-bus-events", timeout, move |s, _| {
            g.call_on_bus_events(s, &b, dropped)
        })?;
        Ok(true)
    }

    fn on_terminal_events(&mut self, batch: &[rr::TerminalEvent]) -> Result<bool, Failure> {
        let Some(g) = self.ext.terminal2.clone() else {
            return Ok(false);
        };
        let timeout = self.store.data().shared.limits.call_timeout;
        let b: Vec<_> = batch.iter().map(crate::guest_ext::terminal_event).collect();
        self.call("on-terminal-events", timeout, move |s, _| {
            g.call_on_terminal_events(s, &b)
        })?;
        Ok(true)
    }

    fn on_window_event(
        &mut self,
        event: crabitty_core::plugins::windows::WindowEvent,
    ) -> Result<bool, Failure> {
        let Some(g) = self.ext.windows.clone() else {
            return Ok(false);
        };
        let timeout = self.store.data().shared.limits.call_timeout;
        let e = crate::window_calls::guest_event(event);
        self.call("on-window-event", timeout, move |s, _| {
            g.call_on_window_event(s, e)
        })?;
        Ok(true)
    }

    fn on_capture_events(
        &mut self,
        batch: &[crabitty_plugin_rpc::capture::CaptureEvent],
    ) -> Result<bool, Failure> {
        let Some(g) = self.ext.capture.clone() else {
            return Ok(false);
        };
        let timeout = self.store.data().shared.limits.call_timeout;
        let b: Vec<_> = batch.iter().map(crate::guest_ext::capture_event).collect();
        self.call("on-capture-events", timeout, move |s, _| {
            g.call_on_capture_events(s, &b)
        })?;
        Ok(true)
    }

    fn on_pane_via(
        &mut self,
        vias: &[crabitty_plugin_rpc::hosts::PaneVia],
    ) -> Result<bool, Failure> {
        let Some(g) = self.ext.capture2.clone() else {
            return Ok(false);
        };
        let timeout = self.store.data().shared.limits.call_timeout;
        let b: Vec<_> = vias.iter().map(crate::calls_1_6::guest_via).collect();
        self.call("on-pane-via", timeout, move |s, _| {
            g.call_on_pane_via(s, &b)
        })?;
        Ok(true)
    }

    fn on_ssh_marks_failed(&mut self, pane: u64, alias: &str) -> Result<bool, Failure> {
        let Some(g) = self.ext.terminal3.clone() else {
            return Ok(false);
        };
        let timeout = self.store.data().shared.limits.call_timeout;
        self.call("on-ssh-marks-failed", timeout, move |s, _| {
            g.call_on_ssh_marks_failed(s, pane, alias)
        })?;
        Ok(true)
    }

    fn view_call(
        &mut self,
        view: &str,
        request: &crabitty_core::views::ViewRequest,
    ) -> Result<Option<crabitty_core::views::ViewAnswer>, Failure> {
        let Some(g) = self.ext.views.clone() else {
            return Ok(None);
        };
        let g2 = self.ext.views2.clone();
        let timeout = self.store.data().shared.limits.call_timeout;
        let export = crate::view_calls::export_name(request);
        self.call(export, timeout, move |s, _| {
            crate::view_calls::component_call(&g, g2.as_ref(), s, view, request)
        })
    }

    fn notify_validate(
        &mut self,
        kind: &str,
        options: &str,
    ) -> Result<Option<Result<(), String>>, Failure> {
        let Some(g) = self.ext.notify.clone() else {
            return Ok(None);
        };
        let timeout = self.store.data().shared.limits.call_timeout;
        let r = self.call("validate", timeout, move |s, _| {
            g.call_validate(s, kind, options)
        })?;
        Ok(Some(r.map_err(|m| crate::sanitize::line(&m, 1024))))
    }

    fn notify_deliver(
        &mut self,
        delivery: &rr::Delivery,
    ) -> Result<Option<Result<rr::Delivered, rr::DeliveryError>>, Failure> {
        let Some(g) = self.ext.notify.clone() else {
            return Ok(None);
        };
        let d = crate::guest_ext::delivery(delivery);
        let r = self.call("deliver", NOTIFY_DEADLINE, move |s, _| {
            g.call_deliver(s, &d)
        })?;
        Ok(Some(crate::guest_ext::delivered(r)))
    }
}

/// Delivers one batch of queued events; returns whether more are queued.
fn deliver(shared: &PluginShared, inst: &mut dyn Guest) -> Result<bool, Failure> {
    let mut more = false;
    if let Some(list) = take_batch(shared) {
        if !list.is_empty() {
            inst.on_events(&list)?;
        }
        more = !lock(&shared.events).is_empty();
    }
    Ok(crate::guest_ext::deliver_ext(shared, inst)? || more)
}

fn report(spec: &Spec, event: WorkerEvent) {
    report_to(&spec.shared, spec.generation, event);
}

/// Reports to the host thread for instance `generation` of `shared`.
pub(crate) fn report_to(shared: &PluginShared, generation: u64, event: WorkerEvent) {
    let _ = shared.env.tx.send(HostMsg::Worker {
        plugin: shared.id.clone(),
        generation,
        event,
    });
}

/// Starts a worker thread.
pub fn spawn(spec: Spec, rx: Receiver<WorkerMsg>) -> std::io::Result<()> {
    let name = format!(
        "plugin-{}",
        spec.shared.id.chars().take(24).collect::<String>()
    );
    std::thread::Builder::new()
        .name(name)
        .spawn(move || run(spec, rx))
        .map(|_| ())
}

fn run(spec: Spec, rx: Receiver<WorkerMsg>) {
    let t0 = Instant::now();
    let mut inst = match activate(&spec) {
        Ok(i) => i,
        Err(f) => {
            report(&spec, WorkerEvent::Failed(f));
            return;
        }
    };
    let us = t0.elapsed().as_micros() as u64;
    report(&spec, WorkerEvent::Activated { us });
    serve(&spec.shared, spec.generation, &mut inst, &rx);
}

/// The loop of an activated instance: calls one at a time, event batches
/// at most every [`BATCH_INTERVAL`], until `Stop`, a failure, or the host
/// thread dropping the queue.
pub(crate) fn serve(
    shared: &PluginShared,
    generation: u64,
    inst: &mut dyn Guest,
    rx: &Receiver<WorkerMsg>,
) {
    let report = |event| report_to(shared, generation, event);
    let mut last_delivery: Option<Instant> = None;
    let mut due: Option<Instant> = None;
    loop {
        let msg = match due {
            Some(d) => match rx.recv_timeout(d.saturating_duration_since(Instant::now())) {
                Ok(m) => Some(m),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => {
                    inst.stop(false, false);
                    return;
                }
            },
            None => match rx.recv() {
                Ok(m) => Some(m),
                Err(_) => {
                    inst.stop(false, false);
                    return;
                }
            },
        };
        let want_events = match msg {
            Some(WorkerMsg::Call(Call::View { view, id, request })) => {
                match crate::view_calls::run(shared, inst, &view, &request) {
                    Ok(answer) => report(WorkerEvent::View { id, answer }),
                    Err(f) => {
                        report(WorkerEvent::Failed(f));
                        return;
                    }
                }
                due.is_some()
            }
            Some(WorkerMsg::Call(call)) => {
                let r = match &call {
                    Call::Hook(_)
                    | Call::Channel(_)
                    | Call::NotifyValidate { .. }
                    | Call::NotifyDeliver { .. } => {
                        crate::guest_ext::run_ext(shared, inst, &call).map(|()| None)
                    }
                    _ => inst.run_call(&call),
                };
                match r {
                    Ok(error) => report(WorkerEvent::Done { call, error }),
                    Err(f) => {
                        report(WorkerEvent::Failed(f));
                        return;
                    }
                }
                due.is_some()
            }
            Some(WorkerMsg::Events) | None => true,
            Some(WorkerMsg::Died(f)) => {
                report(WorkerEvent::Failed(f));
                return;
            }
            Some(WorkerMsg::Stop {
                save_state,
                quitting,
            }) => {
                let state = inst.stop(save_state, quitting);
                report(WorkerEvent::Stopped(state));
                return;
            }
        };
        if want_events {
            let now = Instant::now();
            let ready =
                last_delivery.is_none_or(|t| now.saturating_duration_since(t) >= BATCH_INTERVAL);
            if ready {
                due = None;
                match deliver(shared, inst) {
                    Ok(more) => {
                        last_delivery = Some(Instant::now());
                        if more {
                            due = Some(Instant::now() + BATCH_INTERVAL);
                        }
                    }
                    Err(f) => {
                        report(WorkerEvent::Failed(f));
                        return;
                    }
                }
            } else if due.is_none() {
                due = last_delivery.map(|t| t + BATCH_INTERVAL);
            }
        }
    }
}

/// A channel pair for a worker.
pub fn channel() -> (Sender<WorkerMsg>, Receiver<WorkerMsg>) {
    std::sync::mpsc::channel()
}
