//! The plugin host of this process (`docs/specs/plugins.md` 4.1, 9.1):
//! installed as the core's bridge factory before the first window; the core
//! asks it for a host only after the first frame was presented and only
//! with `plugins.enabled`. On Windows the one executable links the runtime
//! (daily-driver spec 10.1); nothing of it runs before then.

use std::sync::Arc;

use hermitty_plugin_host::platform::PlatformFactory;

/// `clipboard.read` for plugins (after the host's first-use prompt, spec
/// 6.8): `CF_UNICODETEXT` read on the plugin's worker thread. Without a
/// window handle `OpenClipboard` associates the open clipboard with the
/// calling task, which Win32 allows from any thread.
struct WinClipboard;

impl hermitty_plugin_host::seams::ClipboardSource for WinClipboard {
    fn read_text(&self) -> Result<String, String> {
        let units = super::sys::clipboard_get(windows::Win32::Foundation::HWND::default())
            .ok_or_else(|| "the clipboard holds no text or is busy".to_owned())?;
        let end = units.iter().position(|u| *u == 0).unwrap_or(units.len());
        Ok(String::from_utf16_lossy(&units[..end]))
    }
}

/// Installs the factory (cheap: no plugin code runs).
pub(crate) fn install() {
    hermitty_core::plugins::set_bridge_factory(Arc::new(
        PlatformFactory::new().with_clipboard(Arc::new(WinClipboard)),
    ));
}
