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

/// Longest `target` passed with a connection (`user@hostname:port`).
pub const MAX_TARGET: usize = crabitty_plugin_rpc::hosts::MAX_TARGET;
/// Longest `jump` passed with a connection.
pub const MAX_JUMP: usize = crabitty_plugin_rpc::hosts::MAX_JUMP;

/// The first value of `key`.
fn first<'a>(e: &'a Effective, key: &str) -> Option<&'a str> {
    e.get(key)
        .and_then(|v| v.first())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
}

/// `yes`, as ssh prints a flag that is on (`yes` or `true`).
fn on(e: &Effective, key: &str) -> bool {
    first(e, key).is_some_and(|v| v.eq_ignore_ascii_case("yes") || v.eq_ignore_ascii_case("true"))
}

/// Why a connection must go without command marks, from the settings ssh
/// uses for the host; `None` when they may be sent. A command on the ssh
/// line is refused beside a `RemoteCommand` ("Cannot execute command-line
/// and remote command."), needs a terminal (`RequestTTY no` forbids one),
/// needs a shell session (`SessionType` other than `default`), and must
/// not have its input taken away or be sent to the background
/// (`StdinNull`, `ForkAfterAuthentication`).
pub fn plain_reason(e: &Effective) -> Option<&'static str> {
    if first(e, "remotecommand").is_some_and(|v| !v.eq_ignore_ascii_case("none")) {
        return Some("remotecommand");
    }
    if first(e, "requesttty")
        .is_some_and(|v| v.eq_ignore_ascii_case("no") || v.eq_ignore_ascii_case("false"))
    {
        return Some("requesttty");
    }
    if first(e, "sessiontype").is_some_and(|v| !v.eq_ignore_ascii_case("default")) {
        return Some("sessiontype");
    }
    if on(e, "stdinnull") {
        return Some("stdinnull");
    }
    if on(e, "forkafterauthentication") {
        return Some("forkafterauthentication");
    }
    None
}

/// `s` when it is not empty, fits in `max` bytes whole and holds no
/// control character (a fact cut short would be a wrong fact).
fn bounded(s: String, max: usize) -> Option<String> {
    (!s.is_empty() && s.len() <= max && !s.chars().any(char::is_control)).then_some(s)
}

/// Where ssh connects for the host, as `user@hostname:port` (the parts
/// ssh names; at most [`MAX_TARGET`] bytes).
pub fn target(e: &Effective) -> Option<String> {
    let host = first(e, "hostname")?;
    let mut t = String::new();
    if let Some(u) = first(e, "user") {
        t.push_str(u);
        t.push('@');
    }
    t.push_str(host);
    if let Some(p) = first(e, "port") {
        t.push(':');
        t.push_str(p);
    }
    bounded(t, MAX_TARGET)
}

/// The jump hosts ssh uses for the host (`ProxyJump`), when set.
pub fn jump(e: &Effective) -> Option<String> {
    let j = first(e, "proxyjump").filter(|v| !v.eq_ignore_ascii_case("none"))?;
    bounded(j.to_owned(), MAX_JUMP)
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

    /// Broken, this shows command marks sent to a host whose ssh settings
    /// refuse or break a command on the ssh line, or a host connected
    /// plainly for no reason, or the wrong target and jump passed on.
    #[test]
    fn plain_reasons_target_and_jump() {
        let base = "host web\nhostname 10.0.0.1\nuser deploy\nport 2222\nrequesttty auto\nsessiontype default\nstdinnull no\nforkafterauthentication no\nproxyjump none\n";
        let e = parse(base.as_bytes());
        assert_eq!(plain_reason(&e), None);
        assert_eq!(target(&e).as_deref(), Some("deploy@10.0.0.1:2222"));
        assert_eq!(jump(&e), None);
        for (extra, why) in [
            ("remotecommand tmux new -A\n", "remotecommand"),
            ("requesttty no\n", "requesttty"),
            ("requesttty false\n", "requesttty"),
            ("sessiontype none\n", "sessiontype"),
            ("sessiontype subsystem\n", "sessiontype"),
            ("stdinnull yes\n", "stdinnull"),
            ("forkafterauthentication yes\n", "forkafterauthentication"),
        ] {
            // The value printed first is the one ssh uses.
            let e = parse(format!("{extra}{base}").as_bytes());
            assert_eq!(plain_reason(&e), Some(why), "{extra}");
        }
        for fine in [
            "remotecommand none\n",
            "requesttty force\n",
            "requesttty yes\n",
        ] {
            let e = parse(format!("{fine}{base}").as_bytes());
            assert_eq!(plain_reason(&e), None, "{fine}");
        }
        let e = parse(b"hostname h\nproxyjump a@j1:22,j2\n");
        assert_eq!(target(&e).as_deref(), Some("h"));
        assert_eq!(jump(&e).as_deref(), Some("a@j1:22,j2"));
        let long = format!(
            "hostname {}\nproxyjump {}\n",
            "h".repeat(400),
            "j".repeat(400)
        );
        let e = parse(long.as_bytes());
        assert_eq!(target(&e), None);
        assert_eq!(jump(&e), None);
        assert_eq!(target(&parse(b"user u\n")), None);
    }
}
