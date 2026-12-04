//! The window app's side of the plugin host:
//! the process's plugin bridge as the windows reach it, the plugin's
//! attribution in host text, and the pasteboard read a plugin's
//! `clipboard.read` makes (after the host asked the person). The host
//! itself is created by the core after the first frame, from the factory
//! the window app executable installs (`crates/gui/src/main.rs`).

use std::sync::mpsc;
use std::time::Duration;

use crabitty_core::instance::ProcessState;
use crabitty_core::plugin_ui::{Attribution, attribution_parts};
use crabitty_core::plugins::UiEvent;
use dispatch2::DispatchQueue;
use objc2::MainThreadMarker;

use super::{app, sys};

/// The process's state (its plugin bridge), when the process runs and is
/// not busy.
pub(crate) fn process() -> Option<ProcessState> {
    app::with_app(|a| a.instance().process_state().clone())
}

/// Sends a UI event of `plugin` to the bridge.
pub(crate) fn send(plugin: &str, event: UiEvent) {
    if let Some(p) = process() {
        p.with_plugin_bridge(|b| b.ui_event(plugin, event));
    }
}

/// The host's attribution of `plugin` (its sanitised name and trust
/// caption).
pub(crate) fn attribution(plugin: &str) -> Attribution {
    let summary = process()
        .and_then(|p| p.with_plugin_bridge(|b| b.contributions()))
        .and_then(|c| c.plugins.iter().find(|s| s.id == plugin).cloned());
    attribution_parts(summary.as_ref(), plugin)
}

/// The text on the general pasteboard, read on the main thread for a
/// plugin's worker (at most `timeout`).
pub(crate) fn read_clipboard_text(timeout: Duration) -> Result<String, String> {
    let none = || "the clipboard holds no text".to_owned();
    if MainThreadMarker::new().is_some() {
        return sys::pasteboard_get().ok_or_else(none);
    }
    let (tx, rx) = mpsc::channel();
    DispatchQueue::main().exec_async(move || {
        let _ = tx.send(sys::pasteboard_get());
    });
    match rx.recv_timeout(timeout) {
        Ok(Some(t)) => Ok(t),
        Ok(None) => Err(none()),
        Err(_) => Err("the clipboard did not answer in time".to_owned()),
    }
}
