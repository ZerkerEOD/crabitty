//! The channel kinds the GUI delivers local rules' deliveries to
//! (`docs/specs/remote-sessions.md` 14.1, 14.4): `desktop` (the window's
//! Phase 3 path), `log`, `test`, and plugin kinds through the GUI's plugin
//! host.
//!
//! # Plugin kinds and the daemon's endpoint rules (seam)
//!
//! The daemon passes each plugin delivery the channel's `allow_private`
//! host and the per-delivery endpoint grant
//! (`DeliveryEndpoint::for_channel`), and strips URL paths, queries and
//! the secret from failure messages (`redact_message`), all in
//! `crates/sessiond/src/events/endpoint.rs`, which the GUI must not link
//! (`just session-guards`). Until that module moves to the `notify` crate
//! (the change is in the WP-GUIN report), this sink does not copy the
//! rules: SEAM(GUIN, endpoint) it passes neither an `allow_private` host
//! nor a grant, so a channel works only where its plugin's manifest names
//! the endpoint (stricter than the daemon, never looser), and it never
//! logs a plugin's failure text (which may carry a token in a URL), only
//! that it failed.

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use hermitty_core::layout::{PaneId, WindowId};
use hermitty_core::notify::{RuleDesktop, Trigger, shown_inline};
use hermitty_core::plugins::{NotifyDelivery, NotifyKinds};
use hermitty_notify::{BUILTIN_PREFIX, ChannelSink, Delivery, DeliveryError, EventKind, RuleSet};
use serde_json::Value;

use super::store::{EventLog, open_private};
use super::{Shared, now_ms};

/// A desktop delivery older than this (by its event's time) is not shown
/// (the daemon's `desktop::STALE_AFTER`): a journal resumed after a
/// restart does not replay old toasts.
pub const STALE_AFTER_MS: u64 = 60_000;

/// The service of channel secrets in the keychain (the daemon's
/// `actor::services::channel_secret_service`; `notify secret set` writes
/// there).
pub fn channel_secret_service() -> String {
    format!("{}.notify-channels", hermitty_brand::APP_ID)
}

/// Reads a channel's secret (the GUI executable's keychain).
pub trait SecretLookup: Send + Sync {
    /// The secret's text; `Ok(None)` when absent.
    fn get(&self, service: &str, name: &str) -> Result<Option<String>, String>;
}

/// Whether `<ENV_PREFIX>_TEST_CHANNELS=1` (14.1).
pub fn test_channels_enabled(env: &dyn Fn(&str) -> Option<String>) -> bool {
    env(&format!("{}_TEST_CHANNELS", hermitty_brand::ENV_PREFIX)).as_deref() == Some("1")
}

fn failed(retryable: bool, m: impl Into<String>) -> DeliveryError {
    DeliveryError {
        retryable,
        message: m.into(),
    }
}

/// Routes each delivery to its kind.
pub struct Router {
    pub(super) shared: Arc<Shared>,
    pub(super) rules: Arc<RwLock<Arc<RuleSet>>>,
    pub(super) log: Arc<Mutex<EventLog>>,
    pub(super) test_channels: bool,
    pub(super) test_dir: Option<PathBuf>,
}

impl std::fmt::Debug for Router {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Router").finish_non_exhaustive()
    }
}

/// The Phase 3 trigger a desktop delivery is shown as (14.4).
pub fn desktop_trigger(d: &Delivery) -> Trigger {
    let e = d.shown_event();
    let text = |k: &str| match e.data.get(k) {
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    };
    match &e.kind {
        EventKind::OscNotify => Trigger::Program {
            title: text("title"),
            body: text("body"),
            urgency: None,
        },
        EventKind::Bell => Trigger::Bell,
        EventKind::CommandFinished => Trigger::CommandFinished {
            duration: std::time::Duration::from_millis(
                e.data
                    .get("duration_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
            ),
            exit_code: e
                .data
                .get("exit_code")
                .and_then(Value::as_i64)
                .and_then(|c| i32::try_from(c).ok()),
        },
        _ => {
            let mut lines = d.render().lines().skip(1).collect::<Vec<_>>().join(" ");
            if lines.is_empty() {
                lines = e.kind.as_type();
            }
            Trigger::Background {
                title: d.headline(),
                body: lines,
            }
        }
    }
}

impl Router {
    fn desktop(&self, d: &Delivery) -> Result<(), DeliveryError> {
        let ty = d.event.kind.as_type();
        let parked = d.event.pane.as_ref().is_some_and(|p| p.parked);
        let default_rules = self.shared.default_rules();
        // The built-in default rules are the window's inline Phase 3 path:
        // already shown (or dropped by its policy) when the event was
        // raised.
        if d.rule.starts_with(BUILTIN_PREFIX) || shown_inline(&ty, parked, default_rules) {
            return Ok(());
        }
        if now_ms().saturating_sub(d.event.time_ms) > STALE_AFTER_MS {
            return Ok(());
        }
        let target = match &d.event.pane {
            Some(p) => self
                .shared
                .window_of(PaneId(p.id))
                .map(|w| (w, PaneId(p.id))),
            None => self.shared.any_window_pane(),
        };
        let Some((window, pane)) = target else {
            // No window shows it (closed meanwhile): nothing to show.
            return Ok(());
        };
        self.shared.push_desktop(RuleDesktop {
            window,
            pane,
            trigger: desktop_trigger(d),
        });
        Ok(())
    }

    fn test(&self, d: &Delivery) -> Result<(), DeliveryError> {
        if !self.test_channels {
            return Err(failed(
                false,
                format!(
                    "`test` channels need {}_TEST_CHANNELS=1",
                    hermitty_brand::ENV_PREFIX
                ),
            ));
        }
        let rules = self
            .rules
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let options = rules.channel(&d.channel).map(|c| c.options.clone());
        let opt = |k: &str| options.as_ref().and_then(|o| o.get(k)).cloned();
        let fail_first = opt("fail_first").and_then(|v| v.as_integer()).unwrap_or(0);
        if i64::from(d.attempt) < fail_first {
            return Err(failed(true, "scripted failure (`fail_first`)"));
        }
        let path = match opt("path").and_then(|v| v.as_str().map(PathBuf::from)) {
            Some(p) if p.is_absolute() => p,
            Some(_) => return Err(failed(false, "`options.path` must be absolute")),
            None => match &self.test_dir {
                Some(dir) => dir.join(format!("{}.jsonl", d.channel)),
                None => return Err(failed(false, "no state directory")),
            },
        };
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let mut line = d.envelope();
        line.push('\n');
        open_private(&path)
            .and_then(|mut f| f.write_all(line.as_bytes()))
            .map_err(|e| failed(true, format!("writing the test channel's file: {e}")))
    }

    fn plugin(&self, d: &Delivery) -> Result<(), DeliveryError> {
        let Some(kinds) = self.shared.notify_kinds() else {
            return Err(failed(
                false,
                format!("no plugin provides the channel kind `{}`", d.kind),
            ));
        };
        deliver_plugin(
            kinds.as_ref(),
            &self.rules,
            self.shared.secrets.as_deref(),
            d,
        )
    }
}

/// One delivery to a plugin kind (module documentation for the endpoint
/// seam).
pub fn deliver_plugin(
    kinds: &dyn NotifyKinds,
    rules: &RwLock<Arc<RuleSet>>,
    secrets: Option<&dyn SecretLookup>,
    d: &Delivery,
) -> Result<(), DeliveryError> {
    let spec = rules
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .channel(&d.channel)
        .cloned()
        .ok_or_else(|| failed(false, format!("the channel `{}` is gone", d.channel)))?;
    let secret = match (&spec.secret, secrets) {
        (Some(name), Some(s)) => match s.get(&channel_secret_service(), name) {
            Ok(Some(v)) => Some(v),
            Ok(None) => {
                return Err(failed(
                    false,
                    format!("no secret named `{name}` (notify secret set)"),
                ));
            }
            Err(e) => return Err(failed(true, format!("the keychain failed: {e}"))),
        },
        (Some(_), None) => return Err(failed(false, "no keychain for the channel's secret")),
        (None, _) => None,
    };
    let options_json = serde_json::to_string(&spec.options).unwrap_or_else(|_| "{}".into());
    let r = kinds.deliver(NotifyDelivery {
        event_id: d.event.id.clone(),
        channel: d.channel.clone(),
        kind: d.kind.clone(),
        options_json,
        secret,
        text: d.render(),
        envelope_json: d.envelope(),
        attempt: d.attempt + 1,
        // SEAM(GUIN, endpoint): `DeliveryEndpoint::for_channel` once the
        // module is shared (module documentation).
        allow_private_host: None,
        endpoint_grant: None,
    });
    match r {
        Ok(_) => Ok(()),
        // SEAM(GUIN, endpoint): `redact_message` once shared; until then
        // the plugin's text is never logged.
        Err(f) => Err(failed(
            f.retryable,
            format!("the `{}` plugin reported a failure", d.kind),
        )),
    }
}

impl ChannelSink for Router {
    fn deliver(&self, d: &Delivery) -> Result<(), DeliveryError> {
        match d.kind.as_str() {
            "desktop" => self.desktop(d),
            "log" => {
                self.log
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .channel_entry(d);
                Ok(())
            }
            "test" => self.test(d),
            _ => self.plugin(d),
        }
    }
}

/// Which window shows a pane, for desktop deliveries.
pub(super) type PaneWindows = std::collections::HashMap<u64, WindowId>;
