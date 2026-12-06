//! The channel kinds the daemon delivers to (spec 14.1): the built-in
//! `desktop` (14.4), `log`, `push` (to paired devices) and `test`, and
//! plugin kinds through the
//! headless plugin host (WP-PHOST provides that sink; until then, or for a
//! kind no plugin provides, a delivery fails without retry and is logged).
//!
//! The `test` kind (our choices; for the exit tests): only when
//! `<ENV_PREFIX>_TEST_CHANNELS=1` was set when the daemon started; each
//! delivery appends the delivery's 12.1 envelope as one JSON line to
//! `options.path` (absolute) or else `<state>/sessiond/test-channels/<channel
//! name>.jsonl` (0600). `options.fail_first = N` makes the first `N`
//! attempts of each delivery fail with a retryable error, so retries can be
//! tested.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use crabitty_notify::{ChannelSink, Delivery, DeliveryError, RuleSet};

use super::desktop::DesktopChannel;
use super::log::EventLog;

/// Whether `<ENV_PREFIX>_TEST_CHANNELS=1` (14.1).
#[must_use]
pub fn test_channels_enabled(env: &dyn Fn(&str) -> Option<String>) -> bool {
    env(&format!("{}_TEST_CHANNELS", crabitty_brand::ENV_PREFIX)).as_deref() == Some("1")
}

/// Routes each delivery to its kind's sink.
pub struct Router {
    /// The desktop channel.
    pub desktop: DesktopChannel,
    /// The event log (the `log` kind writes there).
    pub log: Arc<Mutex<EventLog>>,
    /// The `test` kind is enabled.
    pub test_channels: bool,
    /// Default directory of `test` channel files.
    pub test_dir: PathBuf,
    /// The current rule set (for channel options).
    pub rules: Arc<RwLock<Arc<RuleSet>>>,
    /// Plugin channel kinds (WP-PHOST).
    pub plugins: RwLock<Option<Arc<dyn ChannelSink>>>,
    /// The built-in `push` kind (supporter-services 10.3; WP-SERVICES).
    pub push: RwLock<Option<Arc<dyn crate::msg::PushPort>>>,
}

impl std::fmt::Debug for Router {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Router")
            .field("test_channels", &self.test_channels)
            .finish_non_exhaustive()
    }
}

/// What a push delivery says when this daemon has no push channel: its
/// relay agent or its key store did not start.
pub const PUSH_UNAVAILABLE: &str = "The session daemon cannot send push notifications because \
     its connection to the relay did not start; the session daemon's log says why.";

fn failed(retryable: bool, m: impl Into<String>) -> DeliveryError {
    DeliveryError {
        retryable,
        message: m.into(),
    }
}

impl Router {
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
        let opt_path = options
            .as_ref()
            .and_then(|o| o.get("path"))
            .and_then(|v| v.as_str())
            .map(PathBuf::from);
        let fail_first = options
            .as_ref()
            .and_then(|o| o.get("fail_first"))
            .and_then(|v| v.as_integer())
            .unwrap_or(0);
        if i64::from(d.attempt) < fail_first {
            return Err(failed(true, "scripted failure (`fail_first`)"));
        }
        // A failure after the line was written: the delivery happened but
        // the outbox does not learn it (a crash between delivery and
        // settlement, spec 23.5 test 4).
        let fail_after_write = options
            .as_ref()
            .and_then(|o| o.get("fail_after_write"))
            .and_then(|v| v.as_integer())
            .unwrap_or(0);
        let path = match opt_path {
            Some(p) if p.is_absolute() => p,
            Some(_) => return Err(failed(false, "`options.path` must be absolute")),
            None => self.test_dir.join(format!("{}.jsonl", d.channel)),
        };
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        if fs::symlink_metadata(&path).is_ok_and(|m| !m.is_file()) {
            return Err(failed(
                false,
                "the test channel's file is not a regular file",
            ));
        }
        let mut o = OpenOptions::new();
        o.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.mode(0o600);
        }
        let mut line = d.envelope();
        line.push('\n');
        o.open(&path)
            .and_then(|mut f| f.write_all(line.as_bytes()))
            .map_err(|e| failed(true, format!("writing the test channel's file: {e}")))?;
        if i64::from(d.attempt) < fail_after_write {
            return Err(failed(
                true,
                "scripted failure after writing (`fail_after_write`)",
            ));
        }
        Ok(())
    }
}

impl ChannelSink for Router {
    fn deliver(&self, d: &Delivery) -> Result<(), DeliveryError> {
        match d.kind.as_str() {
            "desktop" => self.desktop.deliver(d),
            "log" => {
                self.log
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .channel_entry(d);
                Ok(())
            }
            "test" => self.test(d),
            "push" => {
                let p = self
                    .push
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                match p {
                    Some(p) => p.deliver(d),
                    None => Err(failed(false, PUSH_UNAVAILABLE)),
                }
            }
            // A delivery journalled before email notifications were
            // removed: say so rather than look for a plugin.
            crabitty_notify::REMOVED_EMAIL_KIND => {
                Err(failed(false, crabitty_notify::REMOVED_EMAIL))
            }
            kind => {
                let p = self
                    .plugins
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                match p {
                    Some(p) => p.deliver(d),
                    None => Err(failed(
                        false,
                        format!("no plugin provides the channel kind `{kind}`"),
                    )),
                }
            }
        }
    }
}
