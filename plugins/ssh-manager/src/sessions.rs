//! "Attach sessions" (remote-sessions spec 10.1): a host's sessions, listed
//! by the remote session daemon, and the command that opens one in a
//! session window.
//!
//! - **Listing** runs the user's own `ssh` through the broker, in batch
//!   mode (no prompt, nothing accepted; a host that needs a password is
//!   listed as unreachable and can still be attached, where the window
//!   asks): `ssh [-F <file>] -o BatchMode=yes -o ConnectTimeout=10 --
//!   <alias> <binary> ls --json`. The alias passes the whitelist of spec
//!   7.2 first ([`crate::alias::validate`]) and always follows `--`; the
//!   remote words are fixed. The remote program is found by the remote
//!   login shell's `PATH` (a configured `remote_command` of the core's
//!   `[session.host."<alias>"]` is not visible to a plugin).
//! - **What the host sent is untrusted**: only the last line that starts
//!   with `{` is read (login scripts may print first), at most
//!   [`MAX_LIST_BYTES`], as the documented `ls --json` object version 1;
//!   at most [`MAX_SESSIONS`] entries; a session whose name is not a valid
//!   session name (spec 8.2, plus the adopted `tmux:` form; never starting
//!   with `-`) is left out, so nothing the host sends can become an option
//!   of the command below.
//! - **Opening** asks the core for a session window through the public
//!   pane surface: a tab running `<binary> attach -H <alias> [-t <name>]
//!   --window` (or `new -H <alias> --window`), which hands the window to
//!   the running application (spec 8.3) and exits. It needs the grant
//!   `pane.open:<binary>`. The plugin never proxies a session or sees its
//!   bytes.

use crate::alias::{self, BadAlias};

/// Most bytes of listing output read.
pub const MAX_LIST_BYTES: usize = 1 << 20;
/// Most sessions offered.
pub const MAX_SESSIONS: usize = 256;
/// Longest session name (spec 8.2).
pub const MAX_NAME: usize = 64;
/// The exit status of `ls` when no daemon runs on the host (spec 8.4).
pub const NOT_RUNNING: i32 = 4;
/// The exit status of a remote command the shell did not find.
pub const NOT_FOUND: i32 = 127;

/// One session as the remote daemon lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteSession {
    /// Name (valid by [`valid_name`]).
    pub name: String,
    /// Tabs.
    pub tabs: u64,
    /// Panes.
    pub panes: u64,
    /// Clients attached now.
    pub clients: u64,
    /// Saved but not running.
    pub dormant: bool,
    /// An adopted tmux session.
    pub tmux: bool,
}

impl RemoteSession {
    /// A short description for the pick list.
    pub fn detail(&self) -> String {
        let mut d = format!(
            "{} tab{}, {} pane{}, {} attached",
            self.tabs,
            if self.tabs == 1 { "" } else { "s" },
            self.panes,
            if self.panes == 1 { "" } else { "s" },
            self.clients
        );
        if self.dormant {
            d.push_str(", dormant");
        }
        if self.tmux {
            d.push_str(", tmux");
        }
        d
    }
}

/// What to open on a host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// A named session.
    Session(String),
    /// The most recently used session.
    MostRecent,
    /// A new session.
    New,
}

impl Target {
    /// The pick item id.
    pub fn id(&self) -> String {
        match self {
            Self::Session(n) => format!("s:{n}"),
            Self::MostRecent => "recent".into(),
            Self::New => "new".into(),
        }
    }

    /// From a pick item id (refusing any name [`valid_name`] refuses).
    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "recent" => Some(Self::MostRecent),
            "new" => Some(Self::New),
            _ => {
                let n = id.strip_prefix("s:")?;
                valid_name(n).then(|| Self::Session(n.to_owned()))
            }
        }
    }
}

/// A session name the plugin passes on: 1 to 64 of `[A-Za-z0-9._-]`, not
/// starting with `-` (so never an option), optionally after `tmux:` (an
/// adopted tmux session, spec 11.1).
pub fn valid_name(name: &str) -> bool {
    let n = name.strip_prefix("tmux:").unwrap_or(name);
    !n.is_empty()
        && n.len() <= MAX_NAME
        && !n.starts_with('-')
        && n.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// The `ssh` arguments that list `alias`'s sessions.
pub fn list_args(ssh_config: Option<&str>, alias: &str) -> Result<Vec<String>, BadAlias> {
    alias::validate(alias)?;
    let mut args = Vec::new();
    if let Some(c) = ssh_config {
        args.extend(["-F".to_owned(), c.to_owned()]);
    }
    args.extend(
        [
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=10",
            "--",
            alias,
            crabitty_brand::BINARY_NAME,
            "ls",
            "--json",
        ]
        .map(str::to_owned),
    );
    Ok(args)
}

/// The command a tab runs to open `target` on `alias` in a session window.
pub fn open_argv(alias: &str, target: &Target) -> Result<Vec<String>, BadAlias> {
    alias::validate(alias)?;
    let b = crabitty_brand::BINARY_NAME.to_owned();
    let host = ["-H".to_owned(), alias.to_owned()];
    let mut v = match target {
        Target::New => vec![b, "new".into()],
        Target::MostRecent | Target::Session(_) => vec![b, "attach".into()],
    };
    v.extend(host);
    if let Target::Session(n) = target {
        if !valid_name(n) {
            return Err(BadAlias("That is not a session name."));
        }
        v.extend(["-t".to_owned(), n.clone()]);
    }
    v.push("--window".into());
    Ok(v)
}

/// The sessions in `ls --json` output (see the module docs).
pub fn parse_list(stdout: &[u8]) -> Result<Vec<RemoteSession>, String> {
    let bytes = &stdout[..stdout.len().min(MAX_LIST_BYTES)];
    let text = String::from_utf8_lossy(bytes);
    let line = text
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| l.starts_with('{'))
        .ok_or("The host printed no session list")?;
    let v: serde_json::Value = serde_json::from_str(line)
        .map_err(|_| "The host sent a session list that could not be read")?;
    if v.get("v").and_then(serde_json::Value::as_u64) != Some(1) {
        return Err("The host's session list is from another version".into());
    }
    let list = v
        .get("sessions")
        .and_then(serde_json::Value::as_array)
        .ok_or("The host sent a session list that could not be read")?;
    let num = |s: &serde_json::Value, k: &str| s.get(k).and_then(serde_json::Value::as_u64);
    let flag = |s: &serde_json::Value, k: &str| {
        s.get(k)
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
    };
    let mut out = Vec::new();
    for s in list {
        if out.len() >= MAX_SESSIONS {
            break;
        }
        let Some(name) = s.get("name").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if !valid_name(name) || out.iter().any(|o: &RemoteSession| o.name == name) {
            continue;
        }
        out.push(RemoteSession {
            name: name.to_owned(),
            tabs: num(s, "tabs").unwrap_or(0),
            panes: num(s, "panes").unwrap_or(0),
            clients: num(s, "clients").unwrap_or(0),
            dormant: flag(s, "dormant"),
            tmux: flag(s, "tmux"),
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const B: &str = crabitty_brand::BINARY_NAME;

    #[test]
    fn list_args_keep_the_alias_after_double_dash_and_fixed_remote_words() {
        assert_eq!(
            list_args(None, "me@web1").unwrap(),
            [
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=10",
                "--",
                "me@web1",
                B,
                "ls",
                "--json"
            ]
        );
        assert_eq!(
            list_args(Some("/etc/ssh/alt"), "web1").unwrap()[..2],
            ["-F", "/etc/ssh/alt"]
        );
        // The whitelist of spec 7.2: shell syntax, options, `%` tokens.
        for bad in [
            "-oProxyCommand=x",
            "web;id",
            "web 1",
            "a%h",
            "a$(id)",
            "",
            "web\n",
        ] {
            assert!(list_args(None, bad).is_err(), "{bad:?}");
            assert!(open_argv(bad, &Target::New).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn open_argv_names_the_host_and_session_and_asks_for_a_window() {
        assert_eq!(
            open_argv("web1", &Target::Session("work".into())).unwrap(),
            [B, "attach", "-H", "web1", "-t", "work", "--window"]
        );
        assert_eq!(
            open_argv("web1", &Target::MostRecent).unwrap(),
            [B, "attach", "-H", "web1", "--window"]
        );
        assert_eq!(
            open_argv("me@web1", &Target::New).unwrap(),
            [B, "new", "-H", "me@web1", "--window"]
        );
        assert!(open_argv("web1", &Target::Session("-t".into())).is_err());
    }

    #[test]
    fn names_are_session_names_only() {
        for ok in ["0", "work", "a.b_c-d", "tmux:main", &"x".repeat(64)] {
            assert!(valid_name(ok), "{ok:?}");
        }
        for bad in [
            "",
            "-x",
            "--window",
            "tmux:",
            "tmux:-x",
            "a b",
            "a;b",
            "a\u{1b}[2J",
            "é",
            &"x".repeat(65),
        ] {
            assert!(!valid_name(bad), "{bad:?}");
        }
        assert_eq!(
            Target::from_id("s:work"),
            Some(Target::Session("work".into()))
        );
        assert_eq!(Target::from_id("s:-H"), None);
        assert_eq!(Target::from_id("recent"), Some(Target::MostRecent));
        assert_eq!(Target::from_id("other"), None);
        for t in [Target::New, Target::MostRecent, Target::Session("w".into())] {
            assert_eq!(Target::from_id(&t.id()), Some(t));
        }
    }

    #[test]
    fn the_listing_is_read_as_untrusted_input() {
        let out = b"Welcome to web1\n{\"v\":1,\"sessions\":[\
            {\"id\":7,\"name\":\"work\",\"tabs\":2,\"panes\":3,\"cols\":120,\"rows\":40,\
             \"policy\":\"smallest\",\"clients\":1,\"created_ms\":1,\"last_attached_ms\":null,\
             \"dormant\":false,\"tmux\":false,\"future\":[1]},\
            {\"id\":8,\"name\":\"--window\",\"tabs\":1},\
            {\"id\":9,\"name\":\"tmux:main\",\"tabs\":1,\"panes\":1,\"tmux\":true},\
            {\"id\":10,\"name\":\"work\"},\
            {\"id\":11},\
            {\"id\":12,\"name\":\"x\\u001b]0;pwned\\u0007\"}]}\n";
        let s = parse_list(out).unwrap();
        assert_eq!(
            s.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["work", "tmux:main"]
        );
        assert_eq!(s[0].detail(), "2 tabs, 3 panes, 1 attached");
        assert_eq!(s[1].detail(), "1 tab, 1 pane, 0 attached, tmux");
        assert!(parse_list(b"").is_err());
        assert!(parse_list(b"{\"v\":2,\"sessions\":[]}").is_err());
        assert!(parse_list(b"{\"v\":1,\"sessions\":{}}").is_err());
        assert!(parse_list(b"{not json").is_err());
        assert_eq!(parse_list(b"{\"v\":1,\"sessions\":[]}\n").unwrap(), []);
        // Many entries: capped.
        let mut big = String::from("{\"v\":1,\"sessions\":[");
        for i in 0..1000 {
            if i > 0 {
                big.push(',');
            }
            big.push_str(&format!("{{\"name\":\"s{i}\"}}"));
        }
        big.push_str("]}");
        assert_eq!(parse_list(big.as_bytes()).unwrap().len(), MAX_SESSIONS);
        // Output over the cap is cut before parsing (and then invalid).
        let mut huge = b"{\"v\":1,\"sessions\":[".to_vec();
        huge.resize(MAX_LIST_BYTES + 10, b' ');
        huge.extend(b"]}");
        assert!(parse_list(&huge).is_err());
    }
}
