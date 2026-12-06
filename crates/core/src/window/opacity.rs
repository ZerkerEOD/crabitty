//! The opacity actions, "More Opaque" and "More Transparent": one step of
//! the background opacity per run, saved as `window.opacity` in the user
//! config file so that every window follows and the next start keeps it
//! (the profile's `opacity` instead in a window whose profile sets one:
//! that is what the window shows).
//!
//! A step starts from the opacity the window is drawn with: under glass
//! that is the glass default while the setting is 1. The file is written
//! the way the settings screen writes it; the running config watcher
//! then brings the change to every window, and a window without a
//! watcher reads the files itself. A toast says the result, also at a
//! limit, where nothing is written.

use std::time::{Duration, Instant};

use super::{BannerKind, TerminalWindow};
use crate::action::ActionError;
use crate::{Host, apply};

/// How long a saved step stands in for the configuration while its reload
/// is on the way. After this the configuration in force counts again (a
/// value on the command line, for one, wins over the file).
const SAVED_STANDS: Duration = Duration::from_secs(2);

impl TerminalWindow {
    /// The background opacity the next step starts from: what the last
    /// step saved while its reload is still on the way, otherwise what
    /// the window is drawn with.
    fn opacity_in_use(&self, now: Instant) -> f32 {
        match self.opacity_saved {
            Some((percent, at)) if now.saturating_duration_since(at) < SAVED_STANDS => {
                f32::from(percent) / 100.0
            }
            _ => self.render_options().opacity,
        }
    }

    /// `opacity_up` and `opacity_down`.
    pub(super) fn step_opacity(
        &mut self,
        host: &mut dyn Host,
        up: bool,
        now: Instant,
    ) -> Result<(), ActionError> {
        let in_use = self.opacity_in_use(now);
        let percent = apply::opacity_step(in_use, self.glass, up);
        if (in_use * 100.0).round() as i32 != i32::from(percent) {
            let path = self.process.config().sources().and_then(|s| s.user).ok_or(
                ActionError::Unavailable("the config file location is not known"),
            )?;
            let edit = self.opacity_edit(f64::from(percent) / 100.0);
            if let Err(e) = crate::instance::apply_edits_to(&path, &[edit]) {
                self.show_banner(
                    format!("Cannot save the background opacity: {e}"),
                    BannerKind::Warning,
                );
                host.request_redraw();
                return Ok(());
            }
            if self.process.config().watching() {
                self.opacity_saved = Some((percent, now));
            } else {
                self.reload_now(host)?;
            }
        }
        self.show_toast(host, super::toast::background(percent), now);
        Ok(())
    }

    /// A reload arrived: a saved step that it shows no longer stands in
    /// for the configuration.
    pub(super) fn opacity_reloaded(&mut self) {
        if let Some((percent, _)) = self.opacity_saved
            && (self.render_options().opacity * 100.0).round() as i32 == i32::from(percent)
        {
            self.opacity_saved = None;
        }
    }
}
