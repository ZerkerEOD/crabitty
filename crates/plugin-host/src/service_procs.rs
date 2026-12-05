//! `processes.list-running` (API 1.5; WIT interface `processes`): the
//! running programs of the account the host runs as, by the names a
//! service plugin declared (`processes.list:<name>,...`). The broker
//! ([`crate::service_broker::Broker::processes_list`]) checks the grant and
//! the rate; the process facts come from `crabitty_pty::proclist` (Linux
//! `/proc`, macOS `libproc`, Windows a Toolhelp snapshot), which describes
//! no process of another account and never returns arguments or the
//! environment.
//!
//! Where a program runs: each answer carries the process's parent chain
//! (`ancestors`), and the plugin compares it with the process ids of the
//! panes it can see (`sessions.pane-info2`). The broker knows nothing of
//! panes, so it stays the same in the window and in the session daemon.

use crabitty_plugin_rpc::api::WitError;
use crabitty_plugin_rpc::procs::ProcessInfo;
use crabitty_plugin_rpc::value::Value;

/// Calls a second a plugin may make.
pub const CALLS_PER_SECOND: u32 = 4;
/// Most processes in one answer.
pub const MAX_FOUND: usize = 256;
/// Most names in one call.
pub const MAX_NAMES: usize = 32;
/// The largest answer, encoded.
pub const MAX_RESULT_BYTES: usize = 256 * 1024;

/// The names to look for: `asked` when every one of them is in `granted`
/// (exactly), every granted name when `asked` is empty.
///
/// # Errors
/// `invalid` for more than [`MAX_NAMES`] names; `denied` for a name not
/// granted, or when nothing is granted.
pub fn names_to_find(asked: &[String], granted: &[String]) -> Result<Vec<String>, WitError> {
    let denied = || WitError::Denied("processes.list".into());
    if asked.len() > MAX_NAMES {
        return Err(WitError::Invalid(format!("at most {MAX_NAMES} names")));
    }
    let mut out: Vec<String> = if asked.is_empty() {
        granted.to_vec()
    } else if asked.iter().all(|a| granted.contains(a)) {
        asked.to_vec()
    } else {
        return Err(denied());
    };
    out.sort();
    out.dedup();
    out.truncate(MAX_NAMES);
    if out.is_empty() {
        return Err(denied());
    }
    Ok(out)
}

/// The wire shape of one found process.
pub fn info(f: crabitty_pty::proclist::Found) -> ProcessInfo {
    ProcessInfo {
        pid: f.pid,
        parent: f.parent,
        started: f.started,
        cwd: f.cwd.map(|c| c.to_string_lossy().into_owned()),
        name: f.name,
        ancestors: f.ancestors,
    }
}

/// `list` cut to [`MAX_FOUND`] entries and to [`MAX_RESULT_BYTES`] encoded
/// (the entries that fit, in order).
pub fn bounded(list: Vec<ProcessInfo>) -> Vec<ProcessInfo> {
    let mut bytes = 0usize;
    let mut out = Vec::new();
    for p in list.into_iter().take(MAX_FOUND) {
        bytes += p.to_bytes().len();
        if bytes > MAX_RESULT_BYTES {
            break;
        }
        out.push(p);
    }
    out
}

/// What the capability log records for a call: the names asked for
/// (`*`: every declared one), never what was found.
pub fn log_target(asked: &[String]) -> String {
    if asked.is_empty() {
        return "*".into();
    }
    crate::sanitize::line(&asked.join(","), 256)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| (*x).to_owned()).collect()
    }

    /// Broken, a plugin could ask about a program it did not declare, a
    /// name that only resembles a declared one would pass, or a call with
    /// no names would look for nothing or for everything.
    #[test]
    fn only_declared_names_are_looked_for() {
        let granted = v(&["claude", "codex"]);
        assert_eq!(names_to_find(&[], &granted), Ok(v(&["claude", "codex"])));
        assert_eq!(names_to_find(&v(&["codex"]), &granted), Ok(v(&["codex"])));
        assert_eq!(
            names_to_find(&v(&["codex", "codex", "claude"]), &granted),
            Ok(v(&["claude", "codex"]))
        );
        for bad in [
            &["ssh"][..],
            &["claude", "bash"],
            &["Claude"],
            &["claude.exe"],
            &[""],
        ] {
            assert_eq!(
                names_to_find(&v(bad), &granted),
                Err(WitError::Denied("processes.list".into())),
                "{bad:?}"
            );
        }
        assert_eq!(
            names_to_find(&[], &[]),
            Err(WitError::Denied("processes.list".into()))
        );
        let many: Vec<String> = (0..=MAX_NAMES).map(|i| format!("n{i}")).collect();
        assert!(matches!(
            names_to_find(&many, &many),
            Err(WitError::Invalid(_))
        ));
    }

    /// Broken, an answer could grow past its bounds (count or bytes).
    #[test]
    fn answers_are_bounded() {
        let one = |pid: u32| ProcessInfo {
            pid,
            parent: 1,
            started: 1,
            cwd: Some("/".repeat(4000)),
            name: "claude".into(),
            ancestors: vec![1; 64],
        };
        let big: Vec<ProcessInfo> = (0..300).map(one).collect();
        let cut = bounded(big);
        assert!(cut.len() < MAX_FOUND, "the bytes bound cuts first here");
        let size: usize = cut.iter().map(|p| p.to_bytes().len()).sum();
        assert!(size <= MAX_RESULT_BYTES);
        assert_eq!(cut[0].pid, 0);
        assert_eq!(cut.last().unwrap().pid as usize, cut.len() - 1, "in order");
        let small: Vec<ProcessInfo> = (0..300)
            .map(|pid| ProcessInfo {
                cwd: None,
                ancestors: Vec::new(),
                ..one(pid)
            })
            .collect();
        assert_eq!(bounded(small).len(), MAX_FOUND);
        assert_eq!(log_target(&[]), "*");
        assert_eq!(log_target(&v(&["claude", "codex"])), "claude,codex");
    }
}
