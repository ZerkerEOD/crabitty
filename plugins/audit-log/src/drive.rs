//! A history search driven to a deadline by a caller without a plugin host
//! (the command line, the text client): it answers the host calls of
//! [`crate::remote::QueryApi`] itself ([`Driver`], a [`Host`] that can also
//! wait for channel events) and this module turns the API's "ask again"
//! into a loop that ends when every source answered or the deadline came.
//!
//! The caller's reader of this computer's log may be either kind
//! ([`crate::reader::Reader::spawn`] or
//! [`crate::reader::Reader::spawn_read_only`]); its answers are taken here
//! ([`QueryApi::take_local`]), so it must serve no [`crate::proto::Server`]
//! at the same time. A caller whose scope is not being typed sets
//! [`QueryApi::set_rest_ms`] to 0 first, or the first contact waits
//! [`crate::remote::REST_MS`].

use std::time::{Duration, Instant};

use crabitty_plugin_rpc::remote::ChannelEvent;

use crate::query::Filter;
use crate::remote::{QueryApi, SearchPage};
use crate::scope::Scope;
use crate::service::Host;

/// Rows a page holds when the caller does not say.
pub const DEFAULT_LIMIT: usize = 100;
/// The longest single wait for events (local answers arrive without one).
pub const POLL_STEP: Duration = Duration::from_millis(50);

/// The host calls, and the channel events that came since the last poll.
pub trait Driver: Host {
    /// Waits at most `wait` for channel events and returns those that
    /// came (none when the time ran out).
    fn poll(&mut self, wait: Duration) -> Vec<ChannelEvent>;
}

/// The first page of a search over `scope`, at most [`DEFAULT_LIMIT`]
/// rows, once nothing is pending or at `deadline` (then `pending` is still
/// set, and each host's [`crate::remote::Reach`] says where it stands).
pub fn search_until<D: Driver + ?Sized>(
    api: &mut QueryApi,
    driver: &mut D,
    scope: &Scope,
    filter: &Filter,
    deadline: Instant,
) -> SearchPage {
    search_page_until(api, driver, scope, filter, None, DEFAULT_LIMIT, deadline)
}

/// A page of a search over `scope` from `cursor`, at most `limit` rows,
/// once nothing is pending or at `deadline`.
pub fn search_page_until<D: Driver + ?Sized>(
    api: &mut QueryApi,
    driver: &mut D,
    scope: &Scope,
    filter: &Filter,
    cursor: Option<&str>,
    limit: usize,
    deadline: Instant,
) -> SearchPage {
    loop {
        api.take_local();
        let page = api.search_scope(driver, scope, filter, cursor, limit);
        if !page.pending {
            return page;
        }
        let now = Instant::now();
        if now >= deadline {
            return page;
        }
        let events = driver.poll((deadline - now).min(POLL_STEP));
        for e in &events {
            api.on_channel(driver, e);
        }
        api.pump(driver);
    }
}
