//! A pane the terminal itself connects to a host with ssh (feature
//! `REMOTE_MARKS`): what a window tells its own daemon about the
//! connection a plugin asked for, so that the daemon starts the same
//! program a window would and keeps the same facts with the pane.
//!
//! Only facts travel, never a program or its arguments: the daemon builds
//! the ssh command line itself from the alias and the marks asked for,
//! with its own copy of the command that carries the marks. Every text is
//! bounded here (the codec refuses a longer one) and checked again by the
//! daemon, which cleans the three free texts and refuses an alias or a
//! WSL distribution name that does not follow its rule.

use serde::{Deserialize, Serialize};

/// Longest alias, in bytes (the plugin API's bound).
pub const ALIAS_MAX: usize = 255;
/// Longest WSL distribution name, in bytes.
pub const DISTRO_MAX: usize = 64;
/// Longest `target` (`user@hostname:port`), in bytes.
pub const TARGET_MAX: usize = 300;
/// Longest `jump`, in bytes.
pub const JUMP_MAX: usize = 300;
/// Longest `group`, in bytes.
pub const GROUP_MAX: usize = 64;
/// Longest `source` (a plugin id), in bytes.
pub const SOURCE_MAX: usize = 64;
/// Entries of one `LayoutRemotes`: one per launch of the session layout
/// it goes with, at most as many as `NewSessionLayout` has launches.
pub const LAYOUT_REMOTES_MAX: usize = 1040;

/// The command marks asked for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SshMarks {
    /// None: a plain login.
    #[default]
    Plain,
    /// Marks for a POSIX login shell.
    Posix,
    /// Marks for a Windows server's PowerShell.
    PowerShell,
}

/// One connection, as the window knows it (the plugin's facts, already
/// checked by the window; the daemon checks them again).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RemoteSpawn {
    /// The ssh alias (1 to [`ALIAS_MAX`] bytes).
    pub alias: String,
    /// The WSL distribution the ssh runs in (Windows), at most
    /// [`DISTRO_MAX`] bytes; `None`: on the daemon's computer itself.
    pub wsl_distro: Option<String>,
    /// The command marks asked for.
    pub marks: SshMarks,
    /// What `ssh -G` gave, at most [`TARGET_MAX`] bytes.
    pub target: Option<String>,
    /// The jump hosts, at most [`JUMP_MAX`] bytes.
    pub jump: Option<String>,
    /// The plugin's group of the host, at most [`GROUP_MAX`] bytes.
    pub group: Option<String>,
    /// The id of the plugin that asked (1 to [`SOURCE_MAX`] bytes).
    pub source: String,
}

impl RemoteSpawn {
    /// The first field over its bound, or an empty alias or source; `None`
    /// when every field is within its bound. No NUL anywhere.
    #[must_use]
    pub fn bounds_error(&self) -> Option<&'static str> {
        let opt = |v: &Option<String>, max: usize| v.as_ref().is_some_and(|t| t.len() > max);
        let nul = [
            Some(self.alias.as_str()),
            self.wsl_distro.as_deref(),
            self.target.as_deref(),
            self.jump.as_deref(),
            self.group.as_deref(),
            Some(self.source.as_str()),
        ]
        .into_iter()
        .flatten()
        .any(|t| t.contains('\0'));
        if self.alias.is_empty() || self.alias.len() > ALIAS_MAX {
            Some("ssh alias")
        } else if opt(&self.wsl_distro, DISTRO_MAX) {
            Some("WSL distribution")
        } else if opt(&self.target, TARGET_MAX) {
            Some("ssh target")
        } else if opt(&self.jump, JUMP_MAX) {
            Some("ssh jump hosts")
        } else if opt(&self.group, GROUP_MAX) {
            Some("ssh group")
        } else if self.source.is_empty() || self.source.len() > SOURCE_MAX {
            Some("plugin id")
        } else if nul {
            Some("a NUL in an ssh fact")
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> RemoteSpawn {
        RemoteSpawn {
            alias: "web".into(),
            wsl_distro: None,
            marks: SshMarks::Posix,
            target: Some("me@web.example:22".into()),
            jump: None,
            group: Some("Clients".into()),
            source: "dev.example.ssh".into(),
        }
    }

    /// Broken, this shows a field accepted over its bound, an empty alias
    /// or plugin id accepted, or a NUL let through to the daemon's
    /// command line builder.
    #[test]
    fn every_field_has_its_bound() {
        assert_eq!(sample().bounds_error(), None);
        let cases: Vec<(RemoteSpawn, &str)> = vec![
            (
                RemoteSpawn {
                    alias: String::new(),
                    ..sample()
                },
                "ssh alias",
            ),
            (
                RemoteSpawn {
                    alias: "a".repeat(ALIAS_MAX + 1),
                    ..sample()
                },
                "ssh alias",
            ),
            (
                RemoteSpawn {
                    wsl_distro: Some("d".repeat(DISTRO_MAX + 1)),
                    ..sample()
                },
                "WSL distribution",
            ),
            (
                RemoteSpawn {
                    target: Some("t".repeat(TARGET_MAX + 1)),
                    ..sample()
                },
                "ssh target",
            ),
            (
                RemoteSpawn {
                    jump: Some("j".repeat(JUMP_MAX + 1)),
                    ..sample()
                },
                "ssh jump hosts",
            ),
            (
                RemoteSpawn {
                    group: Some("g".repeat(GROUP_MAX + 1)),
                    ..sample()
                },
                "ssh group",
            ),
            (
                RemoteSpawn {
                    source: String::new(),
                    ..sample()
                },
                "plugin id",
            ),
            (
                RemoteSpawn {
                    group: Some("a\0b".into()),
                    ..sample()
                },
                "a NUL in an ssh fact",
            ),
        ];
        for (r, want) in cases {
            assert_eq!(r.bounds_error(), Some(want), "{r:?}");
        }
        // At the bounds.
        let at = RemoteSpawn {
            alias: "a".repeat(ALIAS_MAX),
            wsl_distro: Some("d".repeat(DISTRO_MAX)),
            target: Some("t".repeat(TARGET_MAX)),
            jump: Some("j".repeat(JUMP_MAX)),
            group: Some("g".repeat(GROUP_MAX)),
            source: "s".repeat(SOURCE_MAX),
            marks: SshMarks::PowerShell,
        };
        assert_eq!(at.bounds_error(), None);
    }

    /// Broken, this shows the field order or the marks' numbers changed:
    /// a daemon and a window of builds a round apart would then read each
    /// other's connection wrongly.
    #[test]
    fn the_encoding_is_fixed() {
        let r = RemoteSpawn {
            alias: "w".into(),
            wsl_distro: Some("U".into()),
            marks: SshMarks::PowerShell,
            target: None,
            jump: Some("j".into()),
            group: None,
            source: "p".into(),
        };
        let b = postcard::to_stdvec(&r).unwrap();
        assert_eq!(
            b,
            [1, b'w', 1, 1, b'U', 2, 0, 1, 1, b'j', 0, 1, b'p'],
            "{b:?}"
        );
        assert_eq!(postcard::from_bytes::<RemoteSpawn>(&b).unwrap(), r);
    }
}
