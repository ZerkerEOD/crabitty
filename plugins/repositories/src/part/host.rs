//! What the plugin part asks of the host, behind one trait, so that the
//! logic runs the same over the service channel ([`RpcHost`]) and in tests.
//! There is no call here that reads a file or starts a program of the
//! plugin's choosing.

use std::time::Instant;

use crabitty_plugin_rpc::api::{KeyValue, WitError};
use crabitty_plugin_rpc::call::Response;
use crabitty_plugin_rpc::client::PluginConn;
use crabitty_plugin_rpc::hosts::Placement;
use crabitty_plugin_rpc::own::RepositoryState;
use crabitty_plugin_rpc::remote::{Kinds, PaneInfo};
use crabitty_plugin_rpc::value::{Value, Writer};

use super::mark::Shown;

/// The status item of the manifest.
pub const ITEM: &str = "branch";

/// What the plugin uses of the host.
pub trait Host {
    /// Milliseconds that only go forward.
    fn now_ms(&mut self) -> u64;
    /// A line in the plugin's log.
    fn log(&mut self, text: &str);
    /// Which events come (every pane's).
    fn subscribe(&mut self, kinds: u8) -> Result<(), WitError>;
    /// The settings: key and TOML text; `None` when they did not come.
    fn settings(&mut self) -> Option<Vec<(String, String)>>;
    /// Every pane.
    fn panes(&mut self) -> Vec<PaneInfo>;
    /// One pane; `None` when it is gone.
    fn pane(&mut self, id: u64) -> Option<PaneInfo>;
    /// The state of the repository a pane's folder is in.
    fn pane_state(&mut self, id: u64) -> Result<Option<RepositoryState>, WitError>;
    /// Opens this plugin's own program in a pane.
    fn open(
        &mut self,
        args: &[String],
        folder: Option<&str>,
        placement: Placement,
        window: Option<u64>,
    ) -> Result<u64, WitError>;
    /// Shows the item in a window, or takes it away.
    fn show(&mut self, window: u64, item: Option<&Shown>);
    /// Starts a timer (at least 100 ms); `None` when it was refused.
    fn timer(&mut self, ms: u32, repeat: bool) -> Option<u64>;
    /// Ends a timer.
    fn cancel(&mut self, id: u64);
}

/// The host over the service channel.
#[derive(Debug)]
pub struct RpcHost {
    /// The channel.
    pub conn: PluginConn,
    start: Instant,
}

impl RpcHost {
    /// Over a connected channel.
    #[must_use]
    pub fn new(conn: PluginConn) -> Self {
        Self {
            conn,
            start: Instant::now(),
        }
    }

    /// A call that returns `result<T, error>`.
    fn ask<T: Value>(&mut self, name: &str, args: &[u8]) -> Result<T, WitError> {
        let other = |m: String| WitError::Other(format!("{name}: {m}"));
        match self.conn.call(name, args) {
            Ok((Response::Returned(b), _)) => {
                Result::<T, WitError>::from_bytes(&b).unwrap_or_else(|e| Err(other(e.to_string())))
            }
            Ok((Response::Failed(m), _)) => Err(other(m)),
            Err(e) => Err(other(e.to_string())),
        }
    }
}

/// The arguments of `ui.set-status`.
#[must_use]
pub fn status_args(window: u64, item: Option<&Shown>) -> Vec<u8> {
    let mut w = Vec::new();
    w.string(ITEM);
    Some(window).encode(&mut w);
    w.bool(item.is_some());
    if let Some(s) = item {
        s.text.encode(&mut w);
        Some(s.tooltip.clone()).encode(&mut w);
        Some(s.action.clone()).encode(&mut w);
        w.uleb(s.tone as u64);
    }
    w
}

impl Host for RpcHost {
    fn now_ms(&mut self) -> u64 {
        u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn log(&mut self, text: &str) {
        let mut w = Vec::new();
        // `log.level`: info.
        w.uleb(2);
        w.string(text);
        let _ = self.conn.call("log.write", &w);
    }

    fn subscribe(&mut self, kinds: u8) -> Result<(), WitError> {
        self.ask(
            "events.subscribe",
            &(Kinds(kinds), None::<Vec<u64>>).to_bytes(),
        )
    }

    fn settings(&mut self) -> Option<Vec<(String, String)>> {
        let list: Vec<KeyValue> = self.ask("settings.get-all", &[]).ok()?;
        Some(list.into_iter().map(|kv| (kv.key, kv.value)).collect())
    }

    fn panes(&mut self) -> Vec<PaneInfo> {
        self.ask("terminal.list-panes", &[]).unwrap_or_default()
    }

    fn pane(&mut self, id: u64) -> Option<PaneInfo> {
        self.ask("terminal.pane", &(id,).to_bytes()).ok()
    }

    fn pane_state(&mut self, id: u64) -> Result<Option<RepositoryState>, WitError> {
        self.conn.pane_state(id)
    }

    fn open(
        &mut self,
        args: &[String],
        folder: Option<&str>,
        placement: Placement,
        window: Option<u64>,
    ) -> Result<u64, WitError> {
        self.conn.open_own_program(args, folder, placement, window)
    }

    fn show(&mut self, window: u64, item: Option<&Shown>) {
        // The icon first, so that the item never appears without it.
        if let Some(s) = item {
            let set =
                self.conn
                    .set_status_icon3(ITEM, Some(window), Some(s.icon), s.short.as_deref());
            if let Err(e) = set {
                self.log(&format!("the icon was not set: {e}"));
            }
        }
        let set = self.ask::<()>("ui.set-status", &status_args(window, item));
        // An action's argument holds at most 200 bytes. A press on the mark
        // of a deeper folder goes to the pane's folder, in the same
        // repository.
        let set = match (set, item) {
            (Err(WitError::Invalid(_)), Some(s)) if s.action != "open" => {
                let s = Shown {
                    action: "open".to_owned(),
                    ..s.clone()
                };
                self.ask::<()>("ui.set-status", &status_args(window, Some(&s)))
            }
            (r, _) => r,
        };
        if let Err(e) = set {
            self.log(&format!("the branch mark was not set: {e}"));
        }
    }

    fn timer(&mut self, ms: u32, repeat: bool) -> Option<u64> {
        self.ask("timers.start", &(ms.max(100), repeat).to_bytes())
            .ok()
    }

    fn cancel(&mut self, id: u64) {
        let _ = self.conn.call("timers.cancel", &(id,).to_bytes());
    }
}

#[cfg(test)]
mod tests {
    use crabitty_plugin_rpc::own::RepositoryState;
    use crabitty_plugin_rpc::value::Reader;

    use super::*;
    use crate::part::mark;

    // Broken, the host would read the tooltip as the action, or refuse the
    // whole item.
    #[test]
    fn a_status_travels_in_the_order_of_the_interface() {
        let s = mark::of(&RepositoryState {
            root: "/r".into(),
            branch: Some("main".into()),
            conflicts: 1,
            state_read: true,
            ..RepositoryState::default()
        });
        let b = status_args(3, Some(&s));
        let mut r = Reader::new(&b);
        assert_eq!(r.string().unwrap(), ITEM);
        assert_eq!(Option::<u64>::decode(&mut r).unwrap(), Some(3));
        assert!(r.bool().unwrap());
        assert_eq!(r.string().unwrap(), "main ~1");
        let tip = Option::<String>::decode(&mut r).unwrap();
        assert!(tip.unwrap().starts_with("Branch main"));
        let action = Option::<String>::decode(&mut r).unwrap();
        assert_eq!(action.as_deref(), Some("open:/r"));
        assert_eq!(r.case(4).unwrap(), 3, "error");
        r.finish().unwrap();
        let gone = status_args(3, None);
        assert_eq!(gone.last(), Some(&0));
    }
}
