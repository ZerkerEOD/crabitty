//! The host thread's part of the views of API 1.3
//! (`docs/specs/plugins.md` 25): an instance's `open-view`, `close-view`
//! and `invalidate` become requests for the UI thread; a window's requests
//! wait for the plugin, start it when it is not running, go to its worker
//! at most [`MAX_OUT`] at a time, and every one but `Closed` gets exactly
//! one answer: the plugin's, or a sentence saying why there is none.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::time::Instant;

use crabitty_core::layout::WindowId;
use crabitty_core::plugins::{Invocation, PluginRequest, view_failure};
use crabitty_core::views::{ViewAnswer, ViewRequest, ViewStart};
use crabitty_plugin_api::manifest::ActivationEvent;

use super::{AfterStop, HostLoop, SlotState};
use crate::activation::Failure;
use crate::limits::RateLimiter;
use crate::view_calls::ViewMsg;
use crate::worker::{Call, WorkerMsg};

/// View requests of one plugin out (sent to its worker) at a time.
pub const MAX_OUT: usize = 4;
/// View requests of one plugin waiting beyond those out.
pub const MAX_WAITING: usize = 16;
/// `views.invalidate` calls a second per view; more are joined.
pub const INVALIDATE_PER_SECOND: u32 = 4;
/// The exports a view request calls (`crate::view_calls::export_name`).
const VIEW_EXPORTS: &[&str] = &[
    "search",
    "timeline",
    "details",
    "on-view-action",
    "on-view-closed",
];

/// How an instance's views end (see [`HostLoop::views_end`]).
pub(super) enum End<'a> {
    /// It stopped (switched off, unloaded, quit, or ended after a failure
    /// or a replacement was handled).
    Stopped,
    /// Its files changed while it ran: a new instance follows.
    Replaced,
    /// It failed.
    Failed(&'a Failure),
    /// The plugin was switched off (its instance is still stopping).
    SwitchedOff,
}

/// A request sent to the worker (kept to fail it when no answer comes).
#[derive(Debug)]
struct Out {
    id: u64,
    view: String,
    request: ViewRequest,
}

/// A request waiting for the plugin.
#[derive(Debug)]
struct Waiting {
    view: String,
    id: u64,
    request: ViewRequest,
}

/// The invalidations of one view: the bucket, and a joined call waiting
/// for its token.
#[derive(Debug)]
struct Joined {
    limiter: RateLimiter,
    pending: Option<(Option<String>, Instant)>,
}

/// What the host thread keeps about one plugin's views.
#[derive(Debug, Default)]
struct PluginViews {
    /// The views its instance opened (or the user opened for it).
    open: BTreeSet<String>,
    out: Vec<Out>,
    waiting: VecDeque<Waiting>,
    invalidate: HashMap<String, Joined>,
}

impl PluginViews {
    /// Nothing is kept: the buckets of `invalidate` are kept as long as the
    /// instance runs, so a plugin cannot empty them by waiting a tick.
    fn is_empty(&self) -> bool {
        self.open.is_empty()
            && self.out.is_empty()
            && self.waiting.is_empty()
            && self.invalidate.is_empty()
    }
}

/// The views of every plugin.
#[derive(Debug, Default)]
pub(crate) struct LoopViews {
    plugins: HashMap<String, PluginViews>,
}

impl LoopViews {
    /// Whether `plugin` must stay loaded: a view is open, or a request is
    /// out or waiting.
    pub(super) fn pins(&self, plugin: &str) -> bool {
        self.plugins
            .get(plugin)
            .is_some_and(|p| !p.open.is_empty() || !p.out.is_empty() || !p.waiting.is_empty())
    }

    /// When a joined invalidation is due.
    pub(super) fn next_due(&self) -> Option<Instant> {
        self.plugins
            .values()
            .flat_map(|p| p.invalidate.values())
            .filter_map(|j| j.pending.as_ref().map(|(_, at)| *at))
            .min()
    }
}

// ------------------------------------------------------------- sentences

fn restarted(name: &str) -> String {
    format!("{name} was restarted before it answered.")
}

fn stopped(name: &str) -> String {
    format!("{name} stopped before it answered.")
}

fn too_long(name: &str) -> String {
    format!("{name} took too long to answer.")
}

fn switched_off(name: &str) -> String {
    format!("{name} is switched off.")
}

fn suspended(name: &str) -> String {
    format!("{name} is suspended after repeated failures.")
}

fn cannot_run(name: &str) -> String {
    format!("{name} cannot run here.")
}

fn too_many(name: &str) -> String {
    format!("Too many requests are waiting for {name}.")
}

/// Two invalidations as one: the same source stays, anything else is
/// everything.
fn join(into: &mut Option<String>, other: Option<String>) {
    if *into != other {
        *into = None;
    }
}

impl HostLoop {
    /// Answers request `id` of a window with `why`.
    fn view_fail(&self, plugin: &str, view: &str, id: u64, request: &ViewRequest, why: &str) {
        if let Some(answer) = view_failure(request, why) {
            self.view_answer(plugin, view, id, answer);
        }
    }

    fn view_answer(&self, plugin: &str, view: &str, id: u64, answer: ViewAnswer) {
        self.env.requests.push(PluginRequest::ViewAnswer {
            plugin: plugin.to_owned(),
            view: view.to_owned(),
            id,
            answer,
        });
    }

    /// Whether a message of instance `generation` of `plugin` counts: its
    /// slot's current instance, still alive.
    fn view_sender_alive(&self, plugin: &str, generation: u64) -> bool {
        self.is_current(plugin, generation)
            && self
                .slots
                .iter()
                .any(|s| s.id() == plugin && s.shared.is_some())
    }

    pub(super) fn view_msg(&mut self, m: ViewMsg) {
        match m {
            ViewMsg::Open {
                plugin,
                generation,
                view,
                window,
                start,
            } => {
                if self.view_sender_alive(&plugin, generation) {
                    self.view_opened(&plugin, &view, window.map(WindowId), start);
                }
            }
            ViewMsg::Close {
                plugin,
                generation,
                view,
            } => {
                if self.view_sender_alive(&plugin, generation) {
                    if let Some(p) = self.views.plugins.get_mut(&plugin) {
                        p.open.remove(&view);
                    }
                    self.env
                        .requests
                        .push(PluginRequest::CloseView { plugin, view });
                }
            }
            ViewMsg::Invalidate {
                plugin,
                generation,
                view,
                source,
            } => {
                if self.view_sender_alive(&plugin, generation) {
                    self.view_invalidate(&plugin, view, source, Instant::now());
                }
            }
            ViewMsg::Request {
                plugin,
                view,
                id,
                request,
            } => self.view_request(&plugin, &view, id, request),
        }
    }

    /// Records the view open and asks the UI thread to show it, titled
    /// with the manifest's title.
    fn view_opened(
        &mut self,
        plugin: &str,
        view: &str,
        window: Option<WindowId>,
        start: ViewStart,
    ) {
        let Some(title) = self
            .slots
            .iter()
            .find(|s| s.id() == plugin)
            .and_then(|s| s.manifest.view(view))
            .map(|v| v.title.clone())
        else {
            return;
        };
        self.views
            .plugins
            .entry(plugin.to_owned())
            .or_default()
            .open
            .insert(view.to_owned());
        self.env.requests.push(PluginRequest::OpenView {
            plugin: plugin.to_owned(),
            view: view.to_owned(),
            title,
            window,
            start,
        });
    }

    /// The palette's entry of a view ran: the plugin starts (when it is
    /// not running) and the view opens in the window it ran in, in search.
    pub(super) fn view_open_by_user(&mut self, plugin: &str, view: &str, context: Invocation) {
        let Some(i) = self.slot_idx(plugin) else {
            return;
        };
        let s = &self.slots[i];
        if !s.usable() || s.lifecycle.suspended || s.manifest.view(view).is_none() {
            s.log
                .host("a view's palette entry ran, but the view cannot open");
            return;
        }
        if s.state == SlotState::Idle {
            let reason = self.view_reason(i, view);
            self.activate(plugin, reason, None);
        }
        self.view_opened(
            plugin,
            view,
            context.window,
            ViewStart::Search(String::new()),
        );
    }

    /// Why a plugin starts for `view`: `onView:<view>` when its manifest
    /// declares it, else its normal start for a call.
    fn view_reason(&self, i: usize, view: &str) -> String {
        if self.slots[i]
            .manifest
            .activation
            .contains(&ActivationEvent::View(view.to_owned()))
        {
            format!("onView:{view}")
        } else {
            "onCommand".into()
        }
    }

    /// `views.invalidate`, at most [`INVALIDATE_PER_SECOND`] a second per
    /// view; one over the limit is joined with any other waiting and
    /// delivered when the bucket allows.
    fn view_invalidate(
        &mut self,
        plugin: &str,
        view: String,
        source: Option<String>,
        now: Instant,
    ) {
        let j = self
            .views
            .plugins
            .entry(plugin.to_owned())
            .or_default()
            .invalidate
            .entry(view.clone())
            .or_insert_with(|| Joined {
                limiter: RateLimiter::new(INVALIDATE_PER_SECOND),
                pending: None,
            });
        if let Some((joined, _)) = &mut j.pending {
            join(joined, source);
            return;
        }
        if j.limiter.allow_at(now) {
            self.env.requests.push(PluginRequest::InvalidateView {
                plugin: plugin.to_owned(),
                view,
                source,
            });
        } else {
            let at = now + j.limiter.wait_at(now);
            j.pending = Some((source, at));
        }
    }

    /// Delivers the joined invalidations that are due, and answers the
    /// requests of plugins that are no longer installed.
    pub(super) fn views_tick(&mut self, now: Instant) {
        let mut due = Vec::new();
        for (plugin, p) in &mut self.views.plugins {
            for (view, j) in &mut p.invalidate {
                let Some((_, at)) = &mut j.pending else {
                    continue;
                };
                if *at > now {
                    continue;
                }
                if j.limiter.allow_at(now) {
                    if let Some((source, _)) = j.pending.take() {
                        due.push((plugin.clone(), view.clone(), source));
                    }
                } else {
                    *at = now + j.limiter.wait_at(now);
                }
            }
        }
        for (plugin, view, source) in due {
            self.env.requests.push(PluginRequest::InvalidateView {
                plugin,
                view,
                source,
            });
        }
        let gone: Vec<String> = self
            .views
            .plugins
            .keys()
            .filter(|p| self.slot_idx(p).is_none())
            .cloned()
            .collect();
        for plugin in gone {
            let Some(p) = self.views.plugins.remove(&plugin) else {
                continue;
            };
            let why = format!(
                "No plugin {} is installed.",
                crate::sanitize::line(&plugin, 128)
            );
            for w in p.waiting {
                self.view_fail(&plugin, &w.view, w.id, &w.request, &why);
            }
            for o in p.out {
                self.view_fail(&plugin, &o.view, o.id, &o.request, &why);
            }
            for view in p.open {
                self.env.requests.push(PluginRequest::CloseView {
                    plugin: plugin.clone(),
                    view,
                });
            }
        }
        self.views.plugins.retain(|_, p| !p.is_empty());
    }

    /// A window's request (spec 25.2).
    fn view_request(&mut self, plugin: &str, view: &str, id: u64, request: ViewRequest) {
        let closed = matches!(request, ViewRequest::Closed);
        if closed && let Some(p) = self.views.plugins.get_mut(plugin) {
            p.open.remove(view);
        }
        let Some(i) = self.slot_idx(plugin) else {
            let why = format!(
                "No plugin {} is installed.",
                crate::sanitize::line(plugin, 128)
            );
            self.view_fail(plugin, view, id, &request, &why);
            return;
        };
        let s = &self.slots[i];
        let name = s.manifest.name.clone();
        let refusal = if s.manifest.view(view).is_none() {
            Some(format!(
                "{name} has no view {:?}.",
                crate::sanitize::line(view, 64)
            ))
        } else if s.disabled {
            Some(switched_off(&name))
        } else if s.unavailable.is_some() {
            Some(cannot_run(&name))
        } else if s.lifecycle.suspended {
            Some(suspended(&name))
        } else {
            None
        };
        if let Some(why) = refusal {
            self.view_fail(plugin, view, id, &request, &why);
            return;
        }
        // Nothing to tell a plugin that is not running about a closed view.
        if closed && !matches!(s.state, SlotState::Active | SlotState::Activating) {
            return;
        }
        let p = self.views.plugins.entry(plugin.to_owned()).or_default();
        if p.waiting.len() >= MAX_WAITING {
            // The oldest search, else the oldest request with an answer.
            let drop = p
                .waiting
                .iter()
                .position(|w| matches!(w.request, ViewRequest::Search { .. }))
                .or_else(|| {
                    p.waiting
                        .iter()
                        .position(|w| !matches!(w.request, ViewRequest::Closed))
                });
            match drop.and_then(|at| p.waiting.remove(at)) {
                Some(w) => self.view_fail(plugin, &w.view, w.id, &w.request, &too_many(&name)),
                None => {
                    self.view_fail(plugin, view, id, &request, &too_many(&name));
                    return;
                }
            }
        }
        self.views
            .plugins
            .entry(plugin.to_owned())
            .or_default()
            .waiting
            .push_back(Waiting {
                view: view.to_owned(),
                id,
                request,
            });
        self.views_pump(plugin);
    }

    /// Sends waiting requests of `plugin` to its worker while fewer than
    /// [`MAX_OUT`] are out, starting the plugin when it is not running.
    pub(super) fn views_pump(&mut self, plugin: &str) {
        let Some(i) = self.slot_idx(plugin) else {
            return;
        };
        let Some(p) = self.views.plugins.get_mut(plugin) else {
            return;
        };
        let mut start = None;
        while p.out.len() < MAX_OUT && !p.waiting.is_empty() {
            let s = &mut self.slots[i];
            match s.state {
                SlotState::Active => {
                    let Some(w) = &s.worker else { break };
                    let Some(next) = p.waiting.pop_front() else {
                        break;
                    };
                    s.busy += 1;
                    s.last_call = Instant::now();
                    let _ = w.send(WorkerMsg::Call(Call::View {
                        view: next.view.clone(),
                        id: next.id,
                        request: next.request.clone(),
                    }));
                    p.out.push(Out {
                        id: next.id,
                        view: next.view,
                        request: next.request,
                    });
                }
                SlotState::Activating => break,
                SlotState::Stopping => {
                    start = p.waiting.front().map(|w| w.view.clone());
                    break;
                }
                SlotState::Idle => {
                    // Nothing to tell a plugin that stopped about a
                    // closed view.
                    p.waiting
                        .retain(|w| !matches!(w.request, ViewRequest::Closed));
                    start = p.waiting.front().map(|w| w.view.clone());
                    break;
                }
            }
        }
        let Some(view) = start else { return };
        let name = self.slots[i].manifest.name.clone();
        if self.shutting_down.is_some() {
            self.views_fail_waiting(plugin, &stopped(&name));
            return;
        }
        let reason = self.view_reason(i, &view);
        match self.slots[i].state {
            SlotState::Stopping => {
                // Started again once it has stopped, like a call (4.2).
                if matches!(self.slots[i].after_stop, AfterStop::Nothing) {
                    self.slots[i].after_stop = AfterStop::Reactivate(reason);
                }
            }
            SlotState::Idle => {
                self.activate(plugin, reason, None);
                if self.slots[i].state == SlotState::Idle {
                    // It could not start: nothing will answer what waits.
                    self.views_fail_waiting(plugin, &format!("{name} could not start."));
                }
            }
            SlotState::Active | SlotState::Activating => {}
        }
    }

    fn views_fail_waiting(&mut self, plugin: &str, why: &str) {
        let Some(p) = self.views.plugins.get_mut(plugin) else {
            return;
        };
        let waiting = std::mem::take(&mut p.waiting);
        for w in waiting {
            self.view_fail(plugin, &w.view, w.id, &w.request, why);
        }
    }

    /// The worker answered request `request` of `plugin` (the report's
    /// generation was checked): the answer goes to the window that asked,
    /// unchanged, and the next waiting request may go out.
    pub(super) fn view_answered(&mut self, plugin: &str, request: u64, answer: Option<ViewAnswer>) {
        let Some(i) = self.slot_idx(plugin) else {
            return;
        };
        let s = &mut self.slots[i];
        s.busy = s.busy.saturating_sub(1);
        s.last_call = Instant::now();
        if s.busy == 0 {
            for t in std::mem::take(&mut s.syncs) {
                let _ = t.send(false);
            }
        }
        let out = self.views.plugins.get_mut(plugin).and_then(|p| {
            let at = p.out.iter().position(|o| o.id == request)?;
            Some(p.out.remove(at))
        });
        if let (Some(o), Some(answer)) = (out, answer) {
            self.view_answer(plugin, &o.view, request, answer);
        }
        self.views_pump(plugin);
    }

    /// An instance's views end: its open views close, its requests out are
    /// answered with why (their answers, should they still come, are
    /// dropped by generation), and its waiting requests stay for the next
    /// instance unless none will come.
    pub(super) fn views_end(&mut self, plugin: &str, end: End<'_>) {
        let Some(i) = self.slot_idx(plugin) else {
            return;
        };
        let Some(mut p) = self.views.plugins.remove(plugin) else {
            return;
        };
        let s = &self.slots[i];
        let name = s.manifest.name.clone();
        let out_why = match end {
            End::Replaced => Some(restarted(&name)),
            // A view call of its own ran out of time.
            End::Failed(Failure::Timeout { export }) if VIEW_EXPORTS.contains(&export.as_str()) => {
                Some(too_long(&name))
            }
            End::Failed(_) | End::Stopped => Some(stopped(&name)),
            // Its instance may still answer them while it stops.
            End::SwitchedOff => None,
        };
        let waiting_why = match end {
            End::Replaced => None,
            End::SwitchedOff => Some(switched_off(&name)),
            End::Failed(_) => Some(stopped(&name)),
            End::Stopped if s.disabled => Some(switched_off(&name)),
            End::Stopped if s.unavailable.is_some() => Some(cannot_run(&name)),
            End::Stopped if s.lifecycle.suspended => Some(suspended(&name)),
            End::Stopped if self.shutting_down.is_some() => Some(stopped(&name)),
            End::Stopped => None,
        };
        if let Some(why) = &out_why {
            for o in std::mem::take(&mut p.out) {
                self.view_fail(plugin, &o.view, o.id, &o.request, why);
            }
        }
        if let Some(why) = &waiting_why {
            for w in std::mem::take(&mut p.waiting) {
                self.view_fail(plugin, &w.view, w.id, &w.request, why);
            }
        }
        for view in std::mem::take(&mut p.open) {
            self.env.requests.push(PluginRequest::CloseView {
                plugin: plugin.to_owned(),
                view,
            });
        }
        p.invalidate.clear();
        if !p.is_empty() {
            self.views.plugins.insert(plugin.to_owned(), p);
        }
    }
}

#[cfg(test)]
mod tests;
