//! The host side of the interface of plugin API 1.7 (`ui2`): an icon from
//! a fixed list and a short text for a status item.
//!
//! `ui2.set-status-icon` keeps the rules of `ui.set-status`
//! ([`PluginCtx::set_status`]): not in the session daemon, the grant
//! `ui.status`, an item the manifest declares, the instance's UI call
//! limit. The short text is cleaned to one line and cut to
//! [`limits::STATUS_SHORT`] characters, as `set-status` cuts its text to
//! 48; the host thread keeps the choice beside the status value and counts
//! both calls with the item's one limiter ([`crate::hostloop`]).
//!
//! The same answer reaches components (through the `Host` trait) and
//! service plugins (through [`dispatch`]); over the channel an icon is its
//! case index, and an index past the list does not decode, so the call is
//! refused (`failed`) and nothing is kept.

use crabitty_core::plugin_ui::limits;
use crabitty_core::plugins::StatusIcon as CoreIcon;
use crabitty_plugin_api::Capability;
use crabitty_plugin_rpc::call::Response;
use crabitty_plugin_rpc::status as rs;
use crabitty_plugin_rpc::value::Value;

use crate::bindings::plugin::crabitty::plugin::{types, ui2};
use crate::ctx::PluginCtx;
use crate::hostloop::{HostMsg, StatusLook};
use crate::sanitize;

type Error = types::Error;
type R<T> = Result<T, Error>;

/// The core's icon for the WIT's.
pub fn core_icon(i: ui2::StatusIcon) -> CoreIcon {
    use ui2::StatusIcon as W;
    match i {
        W::Check => CoreIcon::Check,
        W::Cross => CoreIcon::Cross,
        W::Robot => CoreIcon::Robot,
        W::Shield => CoreIcon::Shield,
        W::Record => CoreIcon::Record,
        W::Plug => CoreIcon::Plug,
        W::People => CoreIcon::People,
        W::Lock => CoreIcon::Lock,
        W::Alert => CoreIcon::Alert,
        W::Bell => CoreIcon::Bell,
        W::Search => CoreIcon::Search,
    }
}

/// The WIT's icon for the channel's (the same case, by name).
pub fn wit_icon(i: rs::StatusIcon) -> ui2::StatusIcon {
    use rs::StatusIcon as C;
    use ui2::StatusIcon as W;
    match i {
        C::Check => W::Check,
        C::Cross => W::Cross,
        C::Robot => W::Robot,
        C::Shield => W::Shield,
        C::Record => W::Record,
        C::Plug => W::Plug,
        C::People => W::People,
        C::Lock => W::Lock,
        C::Alert => W::Alert,
        C::Bell => W::Bell,
        C::Search => W::Search,
    }
}

/// The short text as kept: one line, at most [`limits::STATUS_SHORT`]
/// characters; nothing when it is empty or only spaces.
pub fn clean_short(short: Option<&str>) -> Option<String> {
    short
        .map(|t| sanitize::line(t, limits::STATUS_SHORT))
        .filter(|t| !t.trim().is_empty())
}

impl ui2::Host for PluginCtx {
    fn set_status_icon(
        &mut self,
        item: String,
        window: Option<u64>,
        icon: Option<ui2::StatusIcon>,
        short: Option<String>,
    ) -> R<()> {
        self.set_icon(item, window, icon.map(core_icon), short)
    }
}

impl PluginCtx {
    /// `ui2.set-status-icon` and `ui3.set-status-icon` (API 1.8, which has
    /// one icon more): the checks and the message to the host thread.
    pub(crate) fn set_icon(
        &mut self,
        item: String,
        window: Option<u64>,
        icon: Option<CoreIcon>,
        short: Option<String>,
    ) -> R<()> {
        self.no_ui()?;
        self.need(Capability::UiStatus)?;
        if !self.shared.manifest.status.iter().any(|s| s.id == item) {
            return Err(Error::Invalid(format!(
                "status item {item:?} is not declared"
            )));
        }
        let look = icon.map(|i| StatusLook {
            icon: i,
            short: clean_short(short.as_deref()),
        });
        self.rate()?;
        let _ = self.shared.env.tx.send(HostMsg::StatusIcon {
            plugin: self.shared.id.clone(),
            generation: self.shared.generation,
            item,
            window,
            look,
        });
        Ok(())
    }
}

/// Runs the API 1.7 host call of a service (`plugin_rpc::status::names::HOST`).
/// `None` when `name` is not one of them.
pub fn dispatch(c: &mut PluginCtx, name: &str, args: &[u8]) -> Option<Response> {
    use ui2::Host as _;
    if name != rs::names::SET_STATUS_ICON {
        return None;
    }
    Some(match rs::SetStatusIconArgs::from_bytes(args) {
        // `types::Error` has the channel encoding of `WitError`
        // (`crate::service_calls`).
        Ok((item, window, icon, short)) => Response::Returned(
            c.set_status_icon(item, window, icon.map(wit_icon), short)
                .to_bytes(),
        ),
        Err(e) => Response::Failed(format!("{name}: {e}")),
    })
}

#[cfg(test)]
mod tests;
