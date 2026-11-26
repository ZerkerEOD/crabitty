//! The rule that keeps the layout `last` up to date, as a state machine
//! without a clock: the glue starts and stops the timers it asks for and
//! reports what happened.
//!
//! - A window that opened, closed or changed marks the windows as changed
//!   and (re)starts the quiet timer. Nothing is saved while changes keep
//!   coming.
//! - When the quiet timer ends, the layout is saved, unless a save was made
//!   less than [`COOLDOWN_MS`] ago: then the save waits for the cooldown.
//! - Every save attempt starts the cooldown, so there is at most one
//!   attempt in [`COOLDOWN_MS`], whatever the answer. The host allows one
//!   save in 10 seconds; an answer of `limited` keeps the windows marked as
//!   changed and the next attempt comes after the cooldown, never sooner.
//! - A save that failed for another reason is not tried again until the
//!   windows change again.

/// Time between two save attempts: the host's limit of one save in 10
/// seconds, and a margin for timers that fire a little early.
pub const COOLDOWN_MS: u32 = 10_500;

/// Default time the windows must stay the same before a save.
pub const DEFAULT_WAIT_SECONDS: u32 = 5;

/// Longest wait the setting allows.
pub const MAX_WAIT_SECONDS: u32 = 600;

/// What the glue does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Start the quiet timer (milliseconds), stopping a running one first.
    StartQuiet(u32),
    /// Stop the quiet timer.
    StopQuiet,
    /// Start the cooldown timer (milliseconds).
    StartCooldown(u32),
    /// Save the open windows as the layout `last`, replacing it.
    Save,
}

/// What became of a [`Step::Save`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Saved.
    Saved,
    /// The host answered `limited`.
    Limited,
    /// Any other error.
    Failed,
    /// Nothing was asked of the host (no window is open).
    Skipped,
}

/// The rule's state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeepLast {
    on: bool,
    wait_ms: u32,
    /// The windows changed since the last save.
    dirty: bool,
    /// The quiet timer runs.
    quiet: bool,
    /// The cooldown timer runs.
    cooling: bool,
}

impl Default for KeepLast {
    fn default() -> Self {
        Self {
            on: false,
            wait_ms: DEFAULT_WAIT_SECONDS * 1000,
            dirty: false,
            quiet: false,
            cooling: false,
        }
    }
}

impl KeepLast {
    /// Whether the rule is on.
    #[must_use]
    pub fn on(&self) -> bool {
        self.on
    }

    /// The quiet time in milliseconds.
    #[must_use]
    pub fn wait_ms(&self) -> u32 {
        self.wait_ms
    }

    /// The settings were read: whether the rule is on and the quiet time
    /// in seconds (out of range values are brought into range). Turning
    /// the rule on counts as a change, so `last` follows soon; turning it
    /// off stops the quiet timer and forgets the change.
    pub fn configure(&mut self, on: bool, wait_seconds: i64) -> Vec<Step> {
        let seconds = u32::try_from(wait_seconds.clamp(1, i64::from(MAX_WAIT_SECONDS)))
            .unwrap_or(DEFAULT_WAIT_SECONDS);
        self.wait_ms = seconds * 1000;
        match (self.on, on) {
            (false, true) => {
                self.on = true;
                self.changed()
            }
            (true, false) => {
                self.on = false;
                self.dirty = false;
                if std::mem::take(&mut self.quiet) {
                    vec![Step::StopQuiet]
                } else {
                    Vec::new()
                }
            }
            _ => Vec::new(),
        }
    }

    /// A window opened, closed or changed.
    pub fn changed(&mut self) -> Vec<Step> {
        if !self.on {
            return Vec::new();
        }
        self.dirty = true;
        self.quiet = true;
        vec![Step::StartQuiet(self.wait_ms)]
    }

    /// The quiet timer ended.
    pub fn quiet_over(&mut self) -> Vec<Step> {
        self.quiet = false;
        if self.on && self.dirty && !self.cooling {
            vec![Step::Save]
        } else {
            Vec::new()
        }
    }

    /// A [`Step::Save`] ended with `outcome`.
    pub fn saved(&mut self, outcome: Outcome) -> Vec<Step> {
        match outcome {
            Outcome::Skipped => {
                self.dirty = false;
                Vec::new()
            }
            Outcome::Saved | Outcome::Failed | Outcome::Limited => {
                // Only `limited` is tried again, and only after the
                // cooldown.
                self.dirty = outcome == Outcome::Limited;
                self.cooling = true;
                vec![Step::StartCooldown(COOLDOWN_MS)]
            }
        }
    }

    /// The cooldown timer ended.
    pub fn cooldown_over(&mut self) -> Vec<Step> {
        self.cooling = false;
        if self.on && self.dirty && !self.quiet {
            vec![Step::Save]
        } else {
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on(wait_seconds: i64) -> KeepLast {
        let mut k = KeepLast::default();
        assert_eq!(
            k.configure(true, wait_seconds),
            vec![Step::StartQuiet(k.wait_ms())]
        );
        // Turning on counts as a change; let it settle into a save.
        assert_eq!(k.quiet_over(), vec![Step::Save]);
        assert_eq!(
            k.saved(Outcome::Saved),
            vec![Step::StartCooldown(COOLDOWN_MS)]
        );
        assert_eq!(k.cooldown_over(), vec![]);
        k
    }

    #[test]
    fn off_by_default_and_then_nothing_happens() {
        let mut k = KeepLast::default();
        assert!(!k.on());
        assert_eq!(k.changed(), vec![]);
        assert_eq!(k.quiet_over(), vec![]);
        assert_eq!(k.cooldown_over(), vec![]);
        assert_eq!(k.configure(false, 5), vec![]);
    }

    #[test]
    fn a_change_is_saved_once_things_are_quiet() {
        let mut k = on(5);
        assert_eq!(k.changed(), vec![Step::StartQuiet(5000)]);
        // More changes restart the wait; nothing is saved meanwhile.
        assert_eq!(k.changed(), vec![Step::StartQuiet(5000)]);
        assert_eq!(k.changed(), vec![Step::StartQuiet(5000)]);
        assert_eq!(k.quiet_over(), vec![Step::Save]);
        assert_eq!(
            k.saved(Outcome::Saved),
            vec![Step::StartCooldown(COOLDOWN_MS)]
        );
        // Nothing changed since: the cooldown's end saves nothing.
        assert_eq!(k.cooldown_over(), vec![]);
    }

    #[test]
    fn at_most_one_save_attempt_per_cooldown() {
        let mut k = on(1);
        assert_eq!(k.changed(), vec![Step::StartQuiet(1000)]);
        assert_eq!(k.quiet_over(), vec![Step::Save]);
        assert_eq!(
            k.saved(Outcome::Saved),
            vec![Step::StartCooldown(COOLDOWN_MS)]
        );
        // A change during the cooldown waits for the quiet time, then for
        // the end of the cooldown.
        assert_eq!(k.changed(), vec![Step::StartQuiet(1000)]);
        assert_eq!(k.quiet_over(), vec![]);
        assert_eq!(k.cooldown_over(), vec![Step::Save]);
        assert_eq!(
            k.saved(Outcome::Saved),
            vec![Step::StartCooldown(COOLDOWN_MS)]
        );
        // And when the cooldown ends first, the quiet time still counts.
        assert_eq!(k.changed(), vec![Step::StartQuiet(1000)]);
        assert_eq!(k.cooldown_over(), vec![]);
        assert_eq!(k.quiet_over(), vec![Step::Save]);
    }

    #[test]
    fn limited_is_tried_again_only_after_the_cooldown() {
        let mut k = on(1);
        assert_eq!(k.changed(), vec![Step::StartQuiet(1000)]);
        assert_eq!(k.quiet_over(), vec![Step::Save]);
        // Each `limited` answer leads to one more cooldown, never to an
        // immediate retry: every attempt is a timer's end away.
        for _ in 0..5 {
            assert_eq!(
                k.saved(Outcome::Limited),
                vec![Step::StartCooldown(COOLDOWN_MS)]
            );
            assert_eq!(k.quiet_over(), vec![], "no attempt while cooling");
            assert_eq!(k.changed(), vec![Step::StartQuiet(1000)]);
            assert_eq!(k.quiet_over(), vec![], "no attempt while cooling");
            assert_eq!(k.cooldown_over(), vec![Step::Save]);
        }
        assert_eq!(
            k.saved(Outcome::Saved),
            vec![Step::StartCooldown(COOLDOWN_MS)]
        );
        assert_eq!(k.cooldown_over(), vec![]);
    }

    #[test]
    fn a_failed_save_waits_for_the_next_change() {
        let mut k = on(1);
        assert_eq!(k.changed(), vec![Step::StartQuiet(1000)]);
        assert_eq!(k.quiet_over(), vec![Step::Save]);
        assert_eq!(
            k.saved(Outcome::Failed),
            vec![Step::StartCooldown(COOLDOWN_MS)]
        );
        assert_eq!(k.cooldown_over(), vec![], "no retry without a change");
        assert_eq!(k.changed(), vec![Step::StartQuiet(1000)]);
        assert_eq!(k.quiet_over(), vec![Step::Save]);
    }

    #[test]
    fn no_open_window_means_no_save_and_no_cooldown() {
        let mut k = on(1);
        assert_eq!(k.changed(), vec![Step::StartQuiet(1000)]);
        assert_eq!(k.quiet_over(), vec![Step::Save]);
        assert_eq!(k.saved(Outcome::Skipped), vec![]);
        assert_eq!(k.cooldown_over(), vec![]);
        assert_eq!(k.changed(), vec![Step::StartQuiet(1000)]);
        assert_eq!(k.quiet_over(), vec![Step::Save]);
    }

    #[test]
    fn turning_off_stops_the_wait_and_forgets_the_change() {
        let mut k = on(3);
        assert_eq!(k.changed(), vec![Step::StartQuiet(3000)]);
        assert_eq!(k.configure(false, 3), vec![Step::StopQuiet]);
        assert_eq!(k.quiet_over(), vec![]);
        assert_eq!(k.cooldown_over(), vec![]);
        assert_eq!(k.changed(), vec![]);
        // Off again with nothing waiting: nothing to stop.
        assert_eq!(k.configure(false, 3), vec![]);
        // A save that was running when the rule went off ends quietly.
        let mut k = on(3);
        assert_eq!(k.changed(), vec![Step::StartQuiet(3000)]);
        assert_eq!(k.quiet_over(), vec![Step::Save]);
        assert_eq!(k.configure(false, 3), vec![]);
        assert_eq!(
            k.saved(Outcome::Limited),
            vec![Step::StartCooldown(COOLDOWN_MS)]
        );
        assert_eq!(k.cooldown_over(), vec![]);
    }

    #[test]
    fn the_wait_follows_the_setting_within_its_range() {
        let mut k = KeepLast::default();
        assert_eq!(k.wait_ms(), DEFAULT_WAIT_SECONDS * 1000);
        assert_eq!(k.configure(false, 30), vec![]);
        assert_eq!(k.wait_ms(), 30_000);
        assert_eq!(k.configure(false, 0), vec![]);
        assert_eq!(k.wait_ms(), 1000);
        assert_eq!(k.configure(false, -4), vec![]);
        assert_eq!(k.wait_ms(), 1000);
        assert_eq!(k.configure(false, i64::MAX), vec![]);
        assert_eq!(k.wait_ms(), MAX_WAIT_SECONDS * 1000);
        // A change of the wait while on applies to the next change.
        let mut k = on(2);
        assert_eq!(k.configure(true, 7), vec![]);
        assert_eq!(k.changed(), vec![Step::StartQuiet(7000)]);
    }
}
