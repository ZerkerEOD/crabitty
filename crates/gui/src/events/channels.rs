//! The channel kinds the GUI delivers local rules' deliveries to
//! (`docs/specs/remote-sessions.md` 14.1, 14.4): `desktop` (the window's
//! Phase 3 path), `log`, `test`, and plugin kinds through the GUI's plugin
//! host. `push` is the session daemon's (its paired devices): a local pane
//! sends none, and says so. A delivery of the removed kind `email` still
//! in the journal says that it was removed.
//!
//! # Plugin kinds: the daemon's endpoint rules
//!
//! As the daemon does, each plugin delivery gets the channel's
//! `allow_private` host and the per-delivery grant for exactly the
//! channel's own endpoint (`crabitty_notify::endpoint::DeliveryEndpoint`,
//! spec 14.1, owner question 32), and a plugin's failure message is
//! logged without URL paths, queries or the secret
//! (`crabitty_notify::endpoint::redact_message`). The attempt number is
//! 1 for the first attempt (`NotifyDelivery::attempt`).

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use crabitty_core::layout::{PaneId, WindowId};
use crabitty_core::notify::{RuleDesktop, Trigger, shown_inline};
use crabitty_core::plugins::{NotifyDelivery, NotifyKinds};
use crabitty_notify::endpoint::{DeliveryEndpoint, redact_message};
use crabitty_notify::{BUILTIN_PREFIX, ChannelSink, Delivery, DeliveryError, EventKind, RuleSet};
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
    format!("{}.notify-channels", crabitty_brand::APP_ID)
}

/// Reads a channel's secret (the GUI executable's keychain).
pub trait SecretLookup: Send + Sync {
    /// The secret's text; `Ok(None)` when absent.
    fn get(&self, service: &str, name: &str) -> Result<Option<String>, String>;
}

/// Whether `<ENV_PREFIX>_TEST_CHANNELS=1` (14.1).
pub fn test_channels_enabled(env: &dyn Fn(&str) -> Option<String>) -> bool {
    env(&format!("{}_TEST_CHANNELS", crabitty_brand::ENV_PREFIX)).as_deref() == Some("1")
}

/// What a push delivery of a local pane says: pushes go to paired devices
/// through the session daemon, for the panes of its sessions only.
pub const PUSH_FROM_DAEMON: &str = "Push notifications are sent by the session daemon, for the \
     panes of sessions only; this pane is not in a session, so nothing was sent.";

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
                    crabitty_brand::ENV_PREFIX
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
    // The channel's own endpoint (spec 14.1): its `allow_private` host and
    // the grant for exactly that endpoint during this call.
    let endpoint = DeliveryEndpoint::for_channel(&d.kind, &options_json, spec.allow_private);
    let redact_secret = secret.clone();
    let r = kinds.deliver(NotifyDelivery {
        event_id: d.event.id.clone(),
        channel: d.channel.clone(),
        kind: d.kind.clone(),
        options_json,
        secret,
        text: d.render(),
        envelope_json: d.envelope(),
        // `Delivery::attempt` counts the attempts so far.
        attempt: d.attempt + 1,
        allow_private_host: endpoint.allow_private_host,
        endpoint_grant: endpoint.grant.as_ref().map(|e| e.capability()),
    });
    match r {
        Ok(_) => Ok(()),
        // The plugin's message reaches the event log: no URL path or
        // query (tokens), never the secret.
        Err(f) => Err(failed(
            f.retryable,
            redact_message(&f.message, redact_secret.as_deref()),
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
            // Built in, but the session daemon's: never a plugin's kind.
            "push" => Err(failed(false, PUSH_FROM_DAEMON)),
            // A delivery journalled before email notifications were
            // removed: say so rather than look for a plugin.
            crabitty_notify::REMOVED_EMAIL_KIND => {
                Err(failed(false, crabitty_notify::REMOVED_EMAIL))
            }
            _ => self.plugin(d),
        }
    }
}

/// Which window shows a pane, for desktop deliveries.
pub(super) type PaneWindows = std::collections::HashMap<u64, WindowId>;

#[cfg(test)]
mod endpoint_tests {
    //! The GUI's plugin channels follow the daemon's endpoint rules
    //! (`crabitty_notify::endpoint`) and number attempts from 1.

    use super::*;
    use crabitty_core::plugins::NotifyFailure;
    use crabitty_notify::{Event, HostRef, Origin, Template};

    #[derive(Default)]
    struct Kinds(Mutex<Vec<NotifyDelivery>>);

    impl NotifyKinds for Kinds {
        fn kinds(&self) -> Vec<(String, String)> {
            vec![("ntfy".into(), "dev.example.channels".into())]
        }
        fn validate(&self, _: &str, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn deliver(&self, d: NotifyDelivery) -> Result<Option<String>, NotifyFailure> {
            let secret = d.secret.clone().unwrap_or_default();
            self.0.lock().unwrap().push(d);
            Err(NotifyFailure {
                retryable: true,
                message: format!("GET https://ntfy.example/topic?token={secret} failed"),
            })
        }
    }

    struct Secrets;
    impl SecretLookup for Secrets {
        fn get(&self, _: &str, _: &str) -> Result<Option<String>, String> {
            Ok(Some("S3CRET".into()))
        }
    }

    fn rules(allow_private: bool) -> RwLock<Arc<RuleSet>> {
        let t: toml::Table = format!(
            "default_rules = false\n[[channel]]\nname = \"phone\"\nkind = \"ntfy\"\n\
             secret = \"phone-token\"\nallow_private = {allow_private}\n\
             [channel.options]\nserver = \"http://10.0.0.5:8080\"\n"
        )
        .parse()
        .unwrap();
        let (r, d) = RuleSet::load(&t);
        assert!(d.is_empty(), "{d:?}");
        RwLock::new(Arc::new(r))
    }

    fn delivery(attempt: u32) -> Delivery {
        let host = HostRef {
            id: "0123456789abcdef".into(),
            label: "h".into(),
            tags: Vec::new(),
        };
        Delivery {
            event: Event::new(EventKind::Bell, Origin::Client, host, 1_794_837_787_412),
            channel: "phone".into(),
            kind: "ntfy".into(),
            rule: "r".into(),
            template: Template::Short,
            include_command: false,
            attempt,
        }
    }

    #[test]
    fn plugin_channels_get_the_endpoint_grant_and_redacted_failures() {
        let k = Kinds::default();
        let e = deliver_plugin(&k, &rules(true), Some(&Secrets), &delivery(0)).unwrap_err();
        assert!(!e.message.contains("S3CRET"), "{}", e.message);
        assert!(!e.message.contains("topic"), "{}", e.message);
        assert!(e.retryable);
        deliver_plugin(&k, &rules(false), Some(&Secrets), &delivery(1)).unwrap_err();
        let calls = k.0.lock().unwrap().clone();
        assert_eq!(calls[0].attempt, 1, "the first attempt");
        assert_eq!(calls[0].allow_private_host.as_deref(), Some("10.0.0.5"));
        assert_eq!(
            calls[0].endpoint_grant.as_deref(),
            Some("net:http://10.0.0.5:8080/*")
        );
        // Without `allow_private`: plain HTTP to a private address is
        // never granted, and no host is excepted.
        assert_eq!(calls[1].attempt, 2, "after one failed attempt");
        assert_eq!(calls[1].allow_private_host, None);
        assert_eq!(calls[1].endpoint_grant, None);
    }
}
