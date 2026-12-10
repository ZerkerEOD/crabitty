//! Views of plugin API 1.3 in the host (`docs/specs/plugins.md` 25): the
//! plugin's calls `views.open-view`, `close-view` and `invalidate` after
//! their checks, and a window's requests to the plugin's `views-guest`
//! export, for a component (through its worker's `Store`) and for a
//! service (through the RPC names of `plugin_rpc::views`).
//!
//! The conversions between the interface's values (the component bindings
//! and `plugin_rpc::views`) and the core's (`crabitty_core::views`) are
//! here, one function per direction and type, field by field in the order
//! of the WIT. They add no trust and take none away: nothing is cut or
//! cleaned here (the core's `crate::views` clamps every answer before
//! anything looks at it), and an answer is passed on as the plugin gave
//! it, its error sentence included.

use crabitty_core::views as cv;
use crabitty_plugin_rpc::value::{Value, ValueError};
use crabitty_plugin_rpc::views as rv;
use wasmtime::Store;

use crate::activation::Failure;
use crate::bindings::plugin::crabitty::plugin::{types, views};
use crate::bindings::plugin::exports::crabitty::plugin::views_guest as vg;
use crate::bindings::plugin::exports::crabitty::plugin::views2_guest as vg2;
use crate::ctx::PluginCtx;
use crate::env::PluginShared;
use crate::hostloop::HostMsg;
use crate::worker::Guest;

type Error = types::Error;
type R<T> = Result<T, Error>;

/// What reaches the host thread about views: an instance's calls (with its
/// generation; one of an instance that is not the slot's current one is
/// dropped) and a window's requests.
#[derive(Debug)]
pub enum ViewMsg {
    /// `views.open-view`.
    Open {
        /// Plugin.
        plugin: String,
        /// The sending instance's generation.
        generation: u64,
        /// View (declared).
        view: String,
        /// The window the plugin named.
        window: Option<u64>,
        /// Where it starts.
        start: cv::ViewStart,
    },
    /// `views.close-view`.
    Close {
        /// Plugin.
        plugin: String,
        /// The sending instance's generation.
        generation: u64,
        /// View (declared).
        view: String,
    },
    /// `views.invalidate`.
    Invalidate {
        /// Plugin.
        plugin: String,
        /// The sending instance's generation.
        generation: u64,
        /// View (declared).
        view: String,
        /// The source that changed (`None`: everything).
        source: Option<String>,
    },
    /// A window's request ([`crabitty_core::plugins::PluginBridge::view_request`]).
    Request {
        /// Plugin.
        plugin: String,
        /// View.
        view: String,
        /// The request's id (unique in the process).
        id: u64,
        /// What it asks.
        request: cv::ViewRequest,
    },
}

// ------------------------------------------------------- plugin to window

/// An id a plugin names in a view call: 1 to 256 bytes without control
/// characters (the interface's rule for sources and blocks).
fn check_id(what: &str, id: &str) -> R<()> {
    if id.is_empty() || id.len() > cv::limits::ID_BYTES || id.chars().any(char::is_control) {
        return Err(Error::Invalid(format!(
            "a {what} is 1 to 256 bytes without control characters"
        )));
    }
    Ok(())
}

fn send(c: &PluginCtx, msg: ViewMsg) {
    let _ = c.shared.env.tx.send(HostMsg::View(msg));
}

/// `views.open-view` after [`PluginCtx::view_call`].
pub(crate) fn open(
    c: &mut PluginCtx,
    view: String,
    window: Option<u64>,
    start: cv::ViewStart,
) -> R<()> {
    c.view_call(&view)?;
    match &start {
        cv::ViewStart::Search(q) => {
            if q.chars().count() > cv::limits::QUERY {
                return Err(Error::Invalid(
                    "a start query is at most 256 characters".into(),
                ));
            }
        }
        cv::ViewStart::Timeline(source, block) => {
            check_id("source", source)?;
            if let Some(b) = block {
                check_id("block", b)?;
            }
        }
    }
    c.rate()?;
    send(
        c,
        ViewMsg::Open {
            plugin: c.shared.id.clone(),
            generation: c.shared.generation,
            view,
            window,
            start,
        },
    );
    Ok(())
}

/// `views.close-view` after [`PluginCtx::view_call`].
pub(crate) fn close(c: &mut PluginCtx, view: String) -> R<()> {
    c.view_call(&view)?;
    c.rate()?;
    send(
        c,
        ViewMsg::Close {
            plugin: c.shared.id.clone(),
            generation: c.shared.generation,
            view,
        },
    );
    Ok(())
}

/// `views.invalidate` after [`PluginCtx::view_call`]; the host thread
/// joins calls over 4 a second per view.
pub(crate) fn invalidate(c: &mut PluginCtx, view: String, source: Option<String>) -> R<()> {
    c.view_call(&view)?;
    if let Some(s) = &source {
        check_id("source", s)?;
    }
    c.rate()?;
    send(
        c,
        ViewMsg::Invalidate {
            plugin: c.shared.id.clone(),
            generation: c.shared.generation,
            view,
            source,
        },
    );
    Ok(())
}

/// `views.view-start` of a component.
pub(crate) fn start_of_wit(s: views::ViewStart) -> cv::ViewStart {
    match s {
        views::ViewStart::Search(q) => cv::ViewStart::Search(q),
        views::ViewStart::Timeline((source, block)) => cv::ViewStart::Timeline(source, block),
    }
}

/// `views.view-start` of a service.
pub(crate) fn start_of_rpc(s: rv::ViewStart) -> cv::ViewStart {
    match s {
        rv::ViewStart::Search(q) => cv::ViewStart::Search(q),
        rv::ViewStart::Timeline(source, block) => cv::ViewStart::Timeline(source, block),
    }
}

// ------------------------------------------------------- window to plugin

/// The sentence of a request the plugin cannot answer: it does not export
/// `views-guest` (a service answers `failed`).
pub fn not_answered(name: &str) -> String {
    format!("{name} does not answer this view.")
}

/// The export a request calls (for the log and a time-out's message).
pub(crate) fn export_name(request: &cv::ViewRequest) -> &'static str {
    match request {
        cv::ViewRequest::Search { .. } => "search",
        cv::ViewRequest::Timeline { .. } => "timeline",
        cv::ViewRequest::Details { .. } => "details",
        cv::ViewRequest::Action { .. } => "on-view-action",
        cv::ViewRequest::Closed => "on-view-closed",
    }
}

/// Runs one request on an instance (on its worker): the answer, or for a
/// plugin without the export the answer [`not_answered`]; `None` for
/// `Closed`. A failure ends the instance.
pub(crate) fn run(
    shared: &PluginShared,
    inst: &mut dyn Guest,
    view: &str,
    request: &cv::ViewRequest,
) -> Result<Option<cv::ViewAnswer>, Failure> {
    let answer = inst.view_call(view, request)?;
    if matches!(request, cv::ViewRequest::Closed) {
        return Ok(None);
    }
    Ok(answer
        .or_else(|| crabitty_core::plugins::view_failure(request, &not_answered(&shared.name))))
}

/// Calls a component's `views-guest` export for `request` (for a search's
/// first page, then its `views2-guest` export when it has one: which hit
/// the page selects, API 1.6).
pub(crate) fn component_call(
    g: &vg::Guest,
    g2: Option<&vg2::Guest>,
    s: &mut Store<PluginCtx>,
    view: &str,
    request: &cv::ViewRequest,
) -> wasmtime::Result<Option<cv::ViewAnswer>> {
    Ok(Some(match request {
        cv::ViewRequest::Search { query, next, max } => {
            let mut r = g
                .call_search(&mut *s, view, query, next.as_deref(), *max)?
                .map(hits_of_wit);
            if let (Ok(h), None, Some(g2)) = (r.as_mut(), next, g2) {
                h.selected = g2
                    .call_selected_at_first(s, view, query)?
                    .map(|i| i as usize);
            }
            cv::ViewAnswer::Hits(r)
        }
        cv::ViewRequest::Timeline {
            source,
            anchor,
            direction,
            max,
        } => cv::ViewAnswer::Page(
            g.call_timeline(
                s,
                view,
                source,
                anchor.as_deref(),
                direction_to_wit(*direction),
                *max,
            )?
            .map(page_of_wit),
        ),
        cv::ViewRequest::Details { source, block } => {
            cv::ViewAnswer::Details(g.call_details(s, view, source, block)?.map(details_of_wit))
        }
        cv::ViewRequest::Action {
            source,
            block,
            action,
        } => cv::ViewAnswer::Done(g.call_on_view_action(s, view, source, block, action)?),
        cv::ViewRequest::Closed => {
            g.call_on_view_closed(s, view)?;
            return Ok(None);
        }
    }))
}

/// A service's call for `request`: the RPC name and the encoded arguments.
pub(crate) fn service_call(view: &str, request: &cv::ViewRequest) -> (&'static str, Vec<u8>) {
    use rv::names as n;
    let view = view.to_owned();
    match request {
        cv::ViewRequest::Search { query, next, max } => {
            let a: rv::SearchArgs = (view, query.clone(), next.clone(), *max);
            (n::SEARCH, a.to_bytes())
        }
        cv::ViewRequest::Timeline {
            source,
            anchor,
            direction,
            max,
        } => {
            let a: rv::TimelineArgs = (
                view,
                source.clone(),
                anchor.clone(),
                direction_to_rpc(*direction),
                *max,
            );
            (n::TIMELINE, a.to_bytes())
        }
        cv::ViewRequest::Details { source, block } => {
            let a: rv::DetailsArgs = (view, source.clone(), block.clone());
            (n::DETAILS, a.to_bytes())
        }
        cv::ViewRequest::Action {
            source,
            block,
            action,
        } => {
            let a: rv::OnViewActionArgs = (view, source.clone(), block.clone(), action.clone());
            (n::ON_VIEW_ACTION, a.to_bytes())
        }
        cv::ViewRequest::Closed => {
            let a: rv::OnViewClosedArgs = (view,);
            (n::ON_VIEW_CLOSED, a.to_bytes())
        }
    }
}

/// A service's returned result for `request`, decoded; `None` for
/// `Closed` (whose result is empty).
pub(crate) fn service_answer(
    request: &cv::ViewRequest,
    bytes: &[u8],
) -> Result<Option<cv::ViewAnswer>, ValueError> {
    Ok(Some(match request {
        cv::ViewRequest::Search { .. } => {
            cv::ViewAnswer::Hits(rv::SearchResult::from_bytes(bytes)?.map(hits_of_rpc))
        }
        cv::ViewRequest::Timeline { .. } => {
            cv::ViewAnswer::Page(rv::TimelineResult::from_bytes(bytes)?.map(page_of_rpc))
        }
        cv::ViewRequest::Details { .. } => {
            cv::ViewAnswer::Details(rv::DetailsResult::from_bytes(bytes)?.map(details_of_rpc))
        }
        cv::ViewRequest::Action { .. } => {
            cv::ViewAnswer::Done(rv::OnViewActionResult::from_bytes(bytes)?)
        }
        cv::ViewRequest::Closed => {
            <()>::from_bytes(bytes)?;
            return Ok(None);
        }
    }))
}

// ------------------------------------------- conversion: component values

fn tone_of_wit(t: vg::Tone) -> cv::Tone {
    match t {
        vg::Tone::Normal => cv::Tone::Normal,
        vg::Tone::Accent => cv::Tone::Accent,
        vg::Tone::Warning => cv::Tone::Warning,
        vg::Tone::Error => cv::Tone::Error,
    }
}

fn direction_to_wit(d: cv::Direction) -> vg::Direction {
    match d {
        cv::Direction::Older => vg::Direction::Older,
        cv::Direction::Newer => vg::Direction::Newer,
        cv::Direction::Around => vg::Direction::Around,
    }
}

fn hit_of_wit(h: vg::Hit) -> cv::Hit {
    cv::Hit {
        source: h.source,
        block: h.block,
        title: h.title,
        detail: h.detail,
        excerpt: h.excerpt,
        badges: h.badges,
        tone: tone_of_wit(h.tone),
        at: h.at,
    }
}

pub(crate) fn hits_of_wit(h: vg::Hits) -> cv::Hits {
    cv::Hits {
        hits: h.hits.into_iter().map(hit_of_wit).collect(),
        next: h.next,
        note: h.note,
        pending: h.pending,
        selected: None,
    }
}

fn body_of_wit(b: vg::Body) -> cv::Body {
    match b {
        vg::Body::Output(o) => cv::Body::Output(cv::Output {
            bytes: o.bytes,
            cols: o.cols,
            cut_before: o.cut_before,
            tail: o.tail.map(|t| cv::OutputTail {
                skipped: t.skipped,
                bytes: t.bytes,
            }),
        }),
        vg::Body::Lines(l) => cv::Body::Lines(l),
        vg::Body::Missing(m) => cv::Body::Missing(m),
    }
}

fn block_of_wit(b: vg::Block) -> cv::Block {
    cv::Block {
        id: b.id,
        command: b.command,
        detail: b.detail,
        badges: b.badges,
        tone: tone_of_wit(b.tone),
        started: b.started,
        ended: b.ended,
        exit: b.exit,
        body: body_of_wit(b.body),
    }
}

pub(crate) fn page_of_wit(p: vg::Page) -> cv::Page {
    cv::Page {
        title: p.title,
        blocks: p.blocks.into_iter().map(block_of_wit).collect(),
        older: p.older,
        newer: p.newer,
        note: p.note,
        pending: p.pending,
    }
}

fn field_of_wit(v: vg::FieldValue) -> cv::FieldValue {
    match v {
        vg::FieldValue::Text(t) => cv::FieldValue::Text(t),
        vg::FieldValue::Time(t) => cv::FieldValue::Time(t),
        vg::FieldValue::DurationMs(d) => cv::FieldValue::DurationMs(d),
        vg::FieldValue::Exit(e) => cv::FieldValue::Exit(e),
    }
}

pub(crate) fn details_of_wit(d: vg::BlockDetails) -> cv::BlockDetails {
    cv::BlockDetails {
        title: d.title,
        fields: d
            .fields
            .into_iter()
            .map(|(label, v)| (label, field_of_wit(v)))
            .collect(),
        actions: d.actions,
    }
}

// ----------------------------------------------- conversion: RPC values

fn tone_of_rpc(t: rv::Tone) -> cv::Tone {
    match t {
        rv::Tone::Normal => cv::Tone::Normal,
        rv::Tone::Accent => cv::Tone::Accent,
        rv::Tone::Warning => cv::Tone::Warning,
        rv::Tone::Error => cv::Tone::Error,
    }
}

fn direction_to_rpc(d: cv::Direction) -> rv::Direction {
    match d {
        cv::Direction::Older => rv::Direction::Older,
        cv::Direction::Newer => rv::Direction::Newer,
        cv::Direction::Around => rv::Direction::Around,
    }
}

fn hit_of_rpc(h: rv::Hit) -> cv::Hit {
    cv::Hit {
        source: h.source,
        block: h.block,
        title: h.title,
        detail: h.detail,
        excerpt: h.excerpt,
        badges: h.badges,
        tone: tone_of_rpc(h.tone),
        at: h.at,
    }
}

pub(crate) fn hits_of_rpc(h: rv::Hits) -> cv::Hits {
    cv::Hits {
        hits: h.hits.into_iter().map(hit_of_rpc).collect(),
        next: h.next,
        note: h.note,
        pending: h.pending,
        selected: None,
    }
}

fn body_of_rpc(b: rv::Body) -> cv::Body {
    match b {
        rv::Body::Output(o) => cv::Body::Output(cv::Output {
            bytes: o.bytes,
            cols: o.cols,
            cut_before: o.cut_before,
            tail: o.tail.map(|t| cv::OutputTail {
                skipped: t.skipped,
                bytes: t.bytes,
            }),
        }),
        rv::Body::Lines(l) => cv::Body::Lines(l),
        rv::Body::Missing(m) => cv::Body::Missing(m),
    }
}

fn block_of_rpc(b: rv::Block) -> cv::Block {
    cv::Block {
        id: b.id,
        command: b.command,
        detail: b.detail,
        badges: b.badges,
        tone: tone_of_rpc(b.tone),
        started: b.started,
        ended: b.ended,
        exit: b.exit,
        body: body_of_rpc(b.body),
    }
}

pub(crate) fn page_of_rpc(p: rv::Page) -> cv::Page {
    cv::Page {
        title: p.title,
        blocks: p.blocks.into_iter().map(block_of_rpc).collect(),
        older: p.older,
        newer: p.newer,
        note: p.note,
        pending: p.pending,
    }
}

fn field_of_rpc(v: rv::FieldValue) -> cv::FieldValue {
    match v {
        rv::FieldValue::Text(t) => cv::FieldValue::Text(t),
        rv::FieldValue::Time(t) => cv::FieldValue::Time(t),
        rv::FieldValue::DurationMs(d) => cv::FieldValue::DurationMs(d),
        rv::FieldValue::Exit(e) => cv::FieldValue::Exit(e),
    }
}

pub(crate) fn details_of_rpc(d: rv::BlockDetails) -> cv::BlockDetails {
    cv::BlockDetails {
        title: d.title,
        fields: d
            .fields
            .into_iter()
            .map(|(label, v)| (label, field_of_rpc(v)))
            .collect(),
        actions: d.actions,
    }
}

#[cfg(test)]
mod tests;
