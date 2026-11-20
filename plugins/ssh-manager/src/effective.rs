//! Effective settings as ssh computes them (owner spec 5.7: "After each
//! write, runs `ssh -G <host>` and compares effective config before and
//! after"). The plugin never re-implements ssh's precedence: it asks ssh
//! (`ssh -G -- <alias>`, an argument form the broker allows) and compares
//! the answers.
//!
//! `ssh -G` evaluates `Match exec` commands of the user's configuration;
//! the app therefore asks before running it when the configuration has any
//! (see [`crate::include::Graph::evaluation_runs_commands`]).

use std::collections::BTreeMap;

use crabitty_plugin_rpc::api::Command;

/// Longest `ssh -G` output parsed.
pub const MAX_OUTPUT: usize = 1 << 20;
/// Most lines parsed.
pub const MAX_LINES: usize = 4096;
/// `ssh -G` is quick; a hung resolver is not waited for long.
pub const TIMEOUT_MS: u32 = 15_000;

/// The effective configuration: keyword → values in order (keywords
/// that repeat, such as `identityfile`, have several).
pub type Effective = BTreeMap<String, Vec<String>>;

/// The `ssh -G` command for `alias`; `config` adds `-F <file>` (tests,
/// and environments whose configuration is not the default).
pub fn command(alias: &str, config: Option<&str>) -> Result<Command, crate::alias::BadAlias> {
    crate::alias::validate(alias)?;
    let mut args = vec!["-G".to_owned()];
    if let Some(c) = config {
        args.push("-F".into());
        args.push(c.into());
    }
    args.push("--".into());
    args.push(alias.into());
    Ok(Command {
        program: "ssh".into(),
        args,
        env: Vec::new(),
        stdin: Vec::new(),
        timeout_ms: TIMEOUT_MS,
    })
}

/// Parses `ssh -G` output (`keyword value...` per line, keywords in lower
/// case). Bounded; lines that are not `keyword value` are skipped.
pub fn parse(out: &[u8]) -> Effective {
    let text = String::from_utf8_lossy(&out[..out.len().min(MAX_OUTPUT)]);
    let mut m = Effective::new();
    for line in text.lines().take(MAX_LINES) {
        let line = line.trim_end_matches('\r');
        let Some((k, v)) = line.split_once(' ') else {
            continue;
        };
        if k.is_empty() || !k.bytes().all(|b| b.is_ascii_alphanumeric()) {
            continue;
        }
        m.entry(k.to_ascii_lowercase())
            .or_default()
            .push(v.chars().filter(|c| !c.is_control()).take(1024).collect());
    }
    m
}

/// One keyword whose effective value changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    /// The keyword.
    pub key: String,
    /// Values before (empty: not set).
    pub before: Vec<String>,
    /// Values after.
    pub after: Vec<String>,
}

/// What changed between two answers.
pub fn diff(before: &Effective, after: &Effective) -> Vec<Change> {
    let mut keys: Vec<&String> = before.keys().chain(after.keys()).collect();
    keys.sort();
    keys.dedup();
    keys.into_iter()
        .filter_map(|k| {
            let b = before.get(k).cloned().unwrap_or_default();
            let a = after.get(k).cloned().unwrap_or_default();
            (a != b).then(|| Change {
                key: k.clone(),
                before: b,
                after: a,
            })
        })
        .collect()
}

/// A report of changes for a text panel.
pub fn describe(alias: &str, changes: &[Change]) -> String {
    if changes.is_empty() {
        return format!("The settings ssh uses for {alias} did not change.\n");
    }
    let mut s = format!("What changed in the settings ssh uses for {alias} (ssh -G):\n");
    for c in changes {
        let show = |v: &[String]| {
            if v.is_empty() {
                "(not set)".to_owned()
            } else {
                v.join(", ")
            }
        };
        s.push_str(&format!(
            "  {}: was {}, now {}\n",
            c.key,
            show(&c.before),
            show(&c.after)
        ));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_diffs() {
        let a = parse(b"host web\nhostname 10.0.0.1\nport 22\nidentityfile ~/.ssh/id_a\nidentityfile ~/.ssh/id_b\nbad-line here\n\x1b[31m red\n");
        assert_eq!(a["identityfile"].len(), 2);
        assert!(!a.contains_key("bad-line"));
        let b = parse(b"host web\nhostname 10.0.0.2\nport 22\nuser deploy\n");
        let d = diff(&a, &b);
        let keys: Vec<&str> = d.iter().map(|c| c.key.as_str()).collect();
        assert_eq!(keys, ["hostname", "identityfile", "user"]);
        assert!(describe("web", &d).contains("hostname: was 10.0.0.1, now 10.0.0.2"));
        let c = command("web", Some("~/.ssh/config")).unwrap();
        assert_eq!(c.args, ["-G", "-F", "~/.ssh/config", "--", "web"]);
        assert!(command("-oProxyCommand=x", None).is_err());
    }
}
