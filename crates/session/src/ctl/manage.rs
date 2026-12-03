//! The commands that change sessions for a program that drives them:
//! `kill` of a pane or a tab (and of a session with `--json` or
//! `--grace`), `forget` (and `kill --dormant`), `new-tab`, `split`, and the
//! answer of `new -d` with `--json`, `--size` or `--on-exit`. They go to
//! the background session service as `ManageLayout`, `ForgetDormant` and
//! `NewSession2` (feature `AUTOMATION`) on a management connection; a
//! service without the feature fails them with exit 5 before anything is
//! sent (`control::need_automation`).
//!
//! `--json`: `kill-schema.json`, `forget-schema.json`, `new-schema.json`,
//! `new-tab-schema.json`, `split-schema.json`.
//!
//! This build parses them and does not have them yet: each fails "not
//! built yet" (exit 1).

use crabitty_core::launch::SessionCommand;

use super::control;
use super::features::not_built;
use super::port::Connector;
use super::run::Console;

/// The JSON Schemas of the `--json` answers.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const KILL_SCHEMA: &str = include_str!("kill-schema.json");
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const FORGET_SCHEMA: &str = include_str!("forget-schema.json");
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const NEW_SCHEMA: &str = include_str!("new-schema.json");
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const NEW_TAB_SCHEMA: &str = include_str!("new-tab-schema.json");
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const SPLIT_SCHEMA: &str = include_str!("split-schema.json");

/// Runs `cmd` (one of the commands of this module); the exit status.
pub(crate) fn run(cmd: &SessionCommand, c: &dyn Connector, con: &mut Console<'_>) -> u8 {
    let _ = c;
    let (json, feature) = match cmd {
        SessionCommand::Kill { json, grace_ms, .. } => (
            *json,
            if grace_ms.is_some() {
                "kill.grace"
            } else {
                "kill.pane"
            },
        ),
        SessionCommand::Forget { json, .. } => (*json, "forget"),
        SessionCommand::NewTab(a) => (a.json, "new_tab"),
        SessionCommand::Split(a) => (a.json, "split"),
        SessionCommand::New(n) => (
            n.json,
            if n.json {
                "new.json"
            } else if n.size.is_some() {
                "new.size"
            } else {
                "new.on_exit"
            },
        ),
        _ => (false, "kill.pane"),
    };
    control::fail(con, json, &not_built(feature))
}
