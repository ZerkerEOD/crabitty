//! What the terminal knows about a pane that connects to a host with ssh
//! because a plugin asked for it (plugin API 1.6, `terminal3.open-ssh` and
//! contributed profiles with ssh facts): the alias, where it ran from,
//! which command marks were asked for, and the facts the plugin found out
//! before (what `ssh -G` printed, the jump hosts, its group of the host).
//!
//! The terminal itself starts that ssh, so these facts are known to it,
//! not told by the host. The plugin that gives them is still not trusted
//! with their text: [`RemoteLaunch::new`] checks the alias and the WSL
//! distribution by their rules and cleans and bounds the rest, and the
//! program and its arguments are always built here, never taken from a
//! plugin.

/// Longest `target`, in bytes.
pub const MAX_TARGET: usize = 300;
/// Longest `jump`, in bytes.
pub const MAX_JUMP: usize = 300;
/// Longest `group`, in bytes.
pub const MAX_GROUP: usize = 64;
/// Longest WSL distribution name, in bytes.
pub const MAX_DISTRO: usize = 64;
/// Longest `source` (a plugin id), in bytes.
pub const MAX_SOURCE: usize = 64;

/// Where the ssh runs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum RemoteEnv {
    /// On this computer.
    #[default]
    Native,
    /// Inside a WSL distribution of this computer (Windows).
    Wsl {
        /// The distribution, checked by [`valid_distro`].
        distro: String,
    },
}

/// The command marks asked for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RemoteMarks {
    /// None: a plain login.
    #[default]
    Plain,
    /// Marks for a POSIX login shell (bash, zsh, fish).
    Posix,
    /// Marks for a Windows server's PowerShell.
    PowerShell,
}

impl RemoteMarks {
    /// The plugin API's name (`terminal3.ssh-marks`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::Posix => "posix",
            Self::PowerShell => "powershell",
        }
    }
}

/// One connection a plugin asked for, checked and cleaned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteLaunch {
    /// The ssh alias, valid by the ssh alias rule.
    pub alias: String,
    /// Where the ssh runs.
    pub env: RemoteEnv,
    /// The command marks asked for.
    pub marks: RemoteMarks,
    /// `user@hostname:port`, cleaned, at most [`MAX_TARGET`] bytes.
    pub target: Option<String>,
    /// The jump hosts, cleaned, at most [`MAX_JUMP`] bytes.
    pub jump: Option<String>,
    /// The plugin's group of the host, cleaned, at most [`MAX_GROUP`]
    /// bytes.
    pub group: Option<String>,
    /// The id of the plugin that asked.
    pub source: String,
}

impl RemoteLaunch {
    /// Checks and cleans what a plugin gave. `Err` is one sentence: the
    /// alias is not one, the WSL distribution name is not one, or the
    /// source is empty. The three texts lose control and hidden format
    /// characters and are cut to their bounds; an empty one is `None`.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        alias: &str,
        env: RemoteEnv,
        marks: RemoteMarks,
        target: Option<&str>,
        jump: Option<&str>,
        group: Option<&str>,
        source: &str,
    ) -> Result<Self, String> {
        if let Some(why) = crabitty_config::remote::ssh_alias_error(alias) {
            return Err(why);
        }
        if let RemoteEnv::Wsl { distro } = &env
            && !valid_distro(distro)
        {
            return Err(
                "a WSL distribution name is 1 to 64 letters, digits, `.`, `-` or `_`".into(),
            );
        }
        let source = clean_text(source, MAX_SOURCE)
            .ok_or_else(|| String::from("the plugin that asked is not named"))?;
        Ok(Self {
            alias: alias.to_owned(),
            env,
            marks,
            target: target.and_then(|t| clean_text(t, MAX_TARGET)),
            jump: jump.and_then(|t| clean_text(t, MAX_JUMP)),
            group: group.and_then(|t| clean_text(t, MAX_GROUP)),
            source,
        })
    }

    /// The program and arguments of a plain connection (no marks):
    /// `ssh -- <alias>`, or from WSL `wsl.exe -d <distro> -- ssh --
    /// <alias>`. Built from checked parts only.
    pub fn plain_argv(&self) -> Vec<String> {
        let ssh = ["ssh".to_owned(), "--".to_owned(), self.alias.clone()];
        match &self.env {
            RemoteEnv::Native => ssh.to_vec(),
            RemoteEnv::Wsl { distro } => {
                let mut v = vec![
                    "wsl.exe".to_owned(),
                    "-d".to_owned(),
                    distro.clone(),
                    "--".to_owned(),
                ];
                v.extend(ssh);
                v
            }
        }
    }

    /// `wsl:<distro>` for a connection from WSL (the audit log's `env`).
    pub fn env_text(&self) -> Option<String> {
        match &self.env {
            RemoteEnv::Native => None,
            RemoteEnv::Wsl { distro } => Some(format!("wsl:{distro}")),
        }
    }
}

/// What became of the command marks of a pane (the plugin API's
/// `pane-via.marks`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ViaMarks {
    /// Command marks were sent with the connection.
    Injected,
    /// None were sent.
    #[default]
    Plain,
    /// They did not work; entries are cut at each Enter.
    FallbackEnter,
}

impl ViaMarks {
    /// The plugin API's name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Injected => "injected",
            Self::Plain => "plain",
            Self::FallbackEnter => "fallback-enter",
        }
    }
}

/// Whether a WSL distribution name is safe to pass to `wsl.exe -d`:
/// letters, digits, `.`, `-`, `_`, 1 to [`MAX_DISTRO`] bytes, not starting
/// with `-` or `.` (the SSH manager's rule).
pub fn valid_distro(name: &str) -> bool {
    (1..=MAX_DISTRO).contains(&name.len())
        && !name.starts_with(['-', '.'])
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
}

/// One line of `s` without control or hidden format characters, trimmed,
/// at most `max` bytes (cut on a character boundary); `None` when nothing
/// is left.
pub fn clean_text(s: &str, max: usize) -> Option<String> {
    let mut line = crate::plugin_ui::sanitize_line(s, max);
    if line.len() > max {
        let mut end = max;
        while !line.is_char_boundary(end) {
            end -= 1;
        }
        line.truncate(end);
    }
    let line = line.trim().to_owned();
    (!line.is_empty()).then_some(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn launch(alias: &str, env: RemoteEnv) -> Result<RemoteLaunch, String> {
        RemoteLaunch::new(
            alias,
            env,
            RemoteMarks::Posix,
            Some("me@web.example:22"),
            None,
            Some("Clients"),
            "dev.example.ssh",
        )
    }

    /// Broken, this shows an alias that ssh would read as an option or
    /// pass to a shell let through, a WSL distribution name with a
    /// separator accepted, or the plain program built with anything but
    /// the checked alias after `--`.
    #[test]
    fn the_alias_and_the_distribution_are_checked_and_the_argv_is_built_here() {
        for bad in [
            "",
            "-oProxyCommand=sh",
            "a b",
            "host\nname",
            "x;rm",
            "%h",
            "user@",
            "[::1",
        ] {
            assert!(launch(bad, RemoteEnv::Native).is_err(), "{bad:?}");
        }
        let l = launch("web", RemoteEnv::Native).unwrap();
        assert_eq!(l.plain_argv(), ["ssh", "--", "web"]);
        assert_eq!(l.env_text(), None);
        let l = launch(
            "me@web",
            RemoteEnv::Wsl {
                distro: "Ubuntu-24.04".into(),
            },
        )
        .unwrap();
        assert_eq!(
            l.plain_argv(),
            ["wsl.exe", "-d", "Ubuntu-24.04", "--", "ssh", "--", "me@web"]
        );
        assert_eq!(l.env_text().as_deref(), Some("wsl:Ubuntu-24.04"));
        let long = "d".repeat(65);
        for bad in ["", "-x", ".x", "a/b", "a b", "a\\b", long.as_str()] {
            assert!(
                launch(
                    "web",
                    RemoteEnv::Wsl {
                        distro: bad.to_owned()
                    }
                )
                .is_err(),
                "{bad:?}"
            );
        }
        assert!(
            RemoteLaunch::new(
                "web",
                RemoteEnv::Native,
                RemoteMarks::Plain,
                None,
                None,
                None,
                "\u{1b}"
            )
            .is_err()
        );
    }

    /// Broken, this shows a text a plugin gave kept with its escape
    /// sequences or line breaks (it is shown and stored later), kept over
    /// its bound, or an empty text kept as an empty fact.
    #[test]
    fn texts_are_cleaned_and_bounded() {
        let l = RemoteLaunch::new(
            "web",
            RemoteEnv::Native,
            RemoteMarks::Plain,
            Some(&format!("me@web\u{1b}[2J\n{}", "x".repeat(400))),
            Some("   "),
            Some(&"é".repeat(40)),
            "dev.example.ssh",
        )
        .unwrap();
        let t = l.target.unwrap();
        assert!(t.len() <= MAX_TARGET, "{}", t.len());
        assert!(!t.chars().any(char::is_control), "{t:?}");
        assert!(t.starts_with("me@web"));
        assert_eq!(l.jump, None);
        let g = l.group.unwrap();
        assert!(g.len() <= MAX_GROUP && g.starts_with('é'), "{g:?}");
        assert_eq!(clean_text("", 10), None);
        assert_eq!(clean_text(" a ", 10).as_deref(), Some("a"));
        assert_eq!(RemoteMarks::PowerShell.as_str(), "powershell");
        assert_eq!(ViaMarks::FallbackEnter.as_str(), "fallback-enter");
    }
}
