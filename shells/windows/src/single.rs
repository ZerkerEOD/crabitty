//! Single-instance requests on the shell's side (daily-driver spec 10).
//! Pure code: what an [`InstanceRequest`] from another launch becomes, and
//! the seams for the core's promised `Instance::open_request`.
//!
//! Order the shell follows for each request (spec 10.3, 10.4; ADR 0126):
//! mark `ipc_request_received`; validate (an unknown profile is
//! `Response::Failed`); reply `Done` **before** the window opens (the
//! client waits at most `RESPONSE_TIMEOUT`); open the tab or window;
//! bring it to the front (the client called `AllowSetForegroundWindow`
//! for us); mark `window_mapped`.

use hermitty_config::Config;
use hermitty_config::model::InstanceOpen;
use hermitty_core::TerminalWindow;
use hermitty_core::instance::WindowRequest;
use hermitty_core::layout::{TabId, WindowId};
use hermitty_core::profile::Detected;
use hermitty_ipc::OpenWindow;

/// What an accepted open request does (mirrors the core's promised
/// `OpenOutcome`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum OpenOutcome {
    /// A tab was opened in an existing window.
    Tab {
        /// The window.
        window: WindowId,
        /// The new tab.
        tab: TabId,
    },
    /// The shell opens a new window for this request.
    NewWindow(WindowRequest),
}

/// The window request for an IPC open, `as_tab` resolved against
/// `instance.open` when the client did not say (`--tab`).
pub(crate) fn window_request(open: &OpenWindow, default: InstanceOpen) -> WindowRequest {
    WindowRequest {
        profile: open.profile.clone(),
        command: open.command.clone(),
        working_directory: open.working_directory.clone(),
        as_tab: open.as_tab.unwrap_or(default == InstanceOpen::Tab),
        activation_token: open.activation_token.clone(),
    }
}

/// Whether `name` names a profile `config` offers (a user profile, or an
/// offered detected one).
pub(crate) fn profile_known(config: &Config, name: &str, detected: &[Detected]) -> bool {
    hermitty_core::profile::resolve(config, name, detected).is_ok()
}

/// The message a client prints for an unknown profile.
pub(crate) fn unknown_profile(name: &str) -> String {
    let clean: String = name.chars().filter(|c| !c.is_control()).collect();
    format!("unknown profile \"{clean}\"")
}

/// Validates an open request against the configuration in force.
pub(crate) fn validate(
    open: &OpenWindow,
    config: &Config,
    detected: &[Detected],
) -> Result<WindowRequest, String> {
    if let Some(p) = open.profile.as_deref()
        && !profile_known(config, p, detected)
    {
        return Err(unknown_profile(p));
    }
    Ok(window_request(open, config.instance.open))
}

/// INTEGRATION: `hermitty_core::instance::Instance::open_request` (promised
/// by the core: validates, opens a tab in the most recent window or asks
/// for a new window). Until it lands, the shell validates here and opens
/// tabs with `TerminalWindow::open_request`, which exists. `target` is the
/// most recently focused window, when there is one.
pub(crate) fn open_request(
    host: &mut dyn hermitty_core::Host,
    target: Option<&mut TerminalWindow>,
    open: &OpenWindow,
    config: &Config,
    detected: &[Detected],
) -> Result<OpenOutcome, String> {
    let request = validate(open, config, detected)?;
    match target {
        Some(w) if request.as_tab => {
            let tab = w.open_request(host, &request).map_err(|e| e.to_string())?;
            Ok(OpenOutcome::Tab {
                window: w.id(),
                tab,
            })
        }
        _ => Ok(OpenOutcome::NewWindow(request)),
    }
}

/// The detected profiles as cached by the core's detection (the core's
/// promised `Instance::open_request` owns this; until then the cache file
/// is read, which costs one small read per request).
pub(crate) fn cached_detected() -> Vec<Detected> {
    use hermitty_core::profile;
    profile::cache_path()
        .and_then(|p| profile::load_cache(&p, profile::inputs_fingerprint()))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::path::PathBuf;

    fn open(profile: Option<&str>, as_tab: Option<bool>) -> OpenWindow {
        OpenWindow {
            profile: profile.map(Into::into),
            command: vec![OsString::from("cmd.exe"), OsString::from("/k")],
            working_directory: Some(PathBuf::from(r"C:\x")),
            as_tab,
            activation_token: None,
        }
    }

    #[test]
    fn as_tab_follows_the_client_then_instance_open() {
        let o = open(None, None);
        assert!(!window_request(&o, InstanceOpen::Window).as_tab);
        assert!(window_request(&o, InstanceOpen::Tab).as_tab);
        assert!(window_request(&open(None, Some(true)), InstanceOpen::Window).as_tab);
        assert!(!window_request(&open(None, Some(false)), InstanceOpen::Tab).as_tab);
        let r = window_request(&o, InstanceOpen::Window);
        assert_eq!(r.command, o.command);
        assert_eq!(r.working_directory, o.working_directory);
    }

    #[test]
    fn unknown_profiles_fail() {
        let mut config = Config::default();
        let e = validate(&open(Some("nope\x1b"), None), &config, &[]).unwrap_err();
        assert_eq!(e, "unknown profile \"nope\"");
        config.profile.insert("work".into(), Default::default());
        assert!(validate(&open(Some("work"), None), &config, &[]).is_ok());
        assert!(validate(&open(None, None), &config, &[]).is_ok());
    }
}
