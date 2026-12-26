//! The host thread's part of the windows of API 1.2: answers of the UI
//! thread to calls about windows, and window events for the plugins that
//! may see windows.

use crabitty_core::plugins::windows::{WindowAnswer, WindowCall, WindowError, WindowEvent};
use crabitty_plugin_api::Capability;

use super::HostLoop;
use crate::caps::Check;
use crate::env::lock;
use crate::window_calls::{Delivered, deliver_answer};

impl HostLoop {
    /// The UI thread answered the call `token` of `plugin`.
    pub(super) fn window_reply(
        &self,
        plugin: &str,
        token: u64,
        result: Result<WindowAnswer, WindowError>,
    ) {
        // The host's own question after a plugin started.
        let asker = lock(&self.env.restore_asks).remove(&token);
        if let Some(asker) = asker {
            if let Ok(WindowAnswer::Count(n)) = result
                && n > 0
            {
                self.window_event_for(&asker, WindowEvent::RestoreAvailable(n));
            }
            return;
        }
        let Delivered::Nobody(result) = deliver_answer(&self.env, token, result) else {
            return;
        };
        // The call gave up waiting. A window that opened all the same
        // still counts for the plugin that asked for it.
        let window = match result {
            Ok(WindowAnswer::Opened { window, .. }) => Some(window.0),
            _ => None,
        };
        if let Some(sh) = self
            .slots
            .iter()
            .find(|s| s.id() == plugin)
            .and_then(|s| s.shared.as_ref())
        {
            sh.ext.windows.late_reply(token, window);
        }
    }

    /// Something happened to a window: every loaded plugin that may see
    /// windows is told. An event neither starts a plugin nor keeps one
    /// loaded. What plugins set for a window that closed (status values
    /// and icons) goes with it.
    pub(super) fn window_event(&mut self, event: WindowEvent) {
        if let WindowEvent::Closed(id) = event {
            for s in &mut self.slots {
                let before = s.status.len() + s.status_icon.len();
                s.status.retain(|(_, w), _| *w != Some(id.0));
                s.status_icon.retain(|(_, w), _| *w != Some(id.0));
                s.status_pending.retain(|(_, w), _| *w != Some(id.0));
                s.status_icon_pending.retain(|(_, w), _| *w != Some(id.0));
                if s.status.len() + s.status_icon.len() != before {
                    self.dirty = true;
                }
            }
        }
        for s in &self.slots {
            let Some(sh) = &s.shared else { continue };
            if let WindowEvent::Closed(id) = event {
                sh.ext.windows.closed(id.0);
            }
            if !matches!(sh.grants.check(&Capability::WindowsRead), Check::Granted) {
                continue;
            }
            if sh.ext.windows.push(event) {
                sh.nudge();
            }
        }
    }

    fn window_event_for(&self, plugin: &str, event: WindowEvent) {
        let Some(sh) = self
            .slots
            .iter()
            .find(|s| s.id() == plugin)
            .and_then(|s| s.shared.as_ref())
        else {
            return;
        };
        if matches!(sh.grants.check(&Capability::WindowsRead), Check::Granted)
            && sh.ext.windows.push(event)
        {
            sh.nudge();
        }
    }

    /// A plugin started: when it may see windows, the host asks the UI
    /// thread whether windows of the last run can be brought back, and
    /// tells the plugin when some can.
    pub(super) fn window_started(&self, plugin: &str) {
        if self.env.mode.is_headless() {
            return;
        }
        let may = self
            .slots
            .iter()
            .find(|s| s.id() == plugin)
            .and_then(|s| s.shared.as_ref())
            .is_some_and(|sh| matches!(sh.grants.check(&Capability::WindowsRead), Check::Granted));
        if !may {
            return;
        }
        let token = self.env.next_id();
        lock(&self.env.restore_asks).insert(token, plugin.to_owned());
        if !self
            .env
            .requests
            .push_window(plugin, token, WindowCall::RestorePending)
        {
            lock(&self.env.restore_asks).remove(&token);
        }
    }
}
