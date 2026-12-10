//! Where configurations live per platform, and WSL distributions as
//! separate SSH environments (ADR 0104; plugins spec 12.1).
//!
//! - Linux and Windows: the user's configuration is `~/.ssh/config`
//!   (Windows: `%USERPROFILE%\.ssh\config`; the broker expands `~` on
//!   both). Win32-OpenSSH's system file is `%ProgramData%\ssh\ssh_config`
//!   (read by ssh itself; the plugin shows the user file).
//! - WSL: every distribution is its own environment with its own
//!   `~/.ssh`, never merged with the Windows one. Its configuration is
//!   reached through the `\\wsl.localhost\<distro>\home\<user>\.ssh\config`
//!   share and its hosts are connected with `wsl.exe -d <distro> -- ssh --
//!   <alias>` (`pane.open:wsl`). Listing distributions needs `wsl.exe -l
//!   -q`, which prints UTF-16LE; the broker has no argument rules for
//!   `wsl.exe` yet, so the list comes from the user (the
//!   `wsl_distributions` setting) until it does.
//!
//! Windows behaviour is type-checked from Linux and owner-verified
//! (the owner's Phase 4 Windows checklist).

/// An SSH environment: the native one, or a WSL distribution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Environment {
    /// The platform's own OpenSSH.
    Native,
    /// A WSL distribution (Windows only).
    Wsl {
        /// Distribution name as `wsl.exe -l` prints it.
        distro: String,
        /// The Linux user whose `~/.ssh` is read.
        user: String,
    },
}

impl Environment {
    /// The main configuration file as the plugin asks the broker for it.
    pub fn main_config(&self) -> String {
        match self {
            Self::Native => "~/.ssh/config".into(),
            Self::Wsl { distro, user } => {
                format!(r"\\wsl.localhost\{distro}\home\{user}\.ssh\config")
            }
        }
    }

    /// The directory relative includes start from.
    pub fn base(&self) -> String {
        match self {
            Self::Native => "~/.ssh".into(),
            Self::Wsl { distro, user } => format!(r"\\wsl.localhost\{distro}\home\{user}\.ssh"),
        }
    }

    /// The argv of a connection to `alias` in this environment.
    pub fn connect_argv(&self, alias: &str) -> Result<Vec<String>, crate::alias::BadAlias> {
        let ssh = crate::alias::connect_argv(alias)?;
        Ok(match self {
            Self::Native => ssh,
            Self::Wsl { distro, .. } => {
                let mut v = vec!["wsl.exe".into(), "-d".into(), distro.clone(), "--".into()];
                v.extend(ssh);
                v
            }
        })
    }

    /// The distribution a connection is opened in (`terminal3.open-ssh`'s
    /// `wsl-distro`); `None` for the native environment.
    pub fn wsl_distro(&self) -> Option<String> {
        match self {
            Self::Native => None,
            Self::Wsl { distro, .. } => Some(distro.clone()),
        }
    }

    /// A short label for groups and titles.
    pub fn label(&self) -> String {
        match self {
            Self::Native => String::new(),
            Self::Wsl { distro, .. } => format!("WSL {distro}"),
        }
    }
}

/// Whether a WSL distribution name is safe to pass to `wsl.exe -d` and
/// to put in a share path: letters, digits, `.`, `-`, `_`, 1 to 64
/// characters, not starting with `-`.
pub fn valid_distro(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && !name.starts_with(['-', '.'])
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
}

/// Whether a Linux user name is safe in a share path.
pub fn valid_user(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && !name.starts_with(['-', '.'])
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
}

/// Parses `wsl.exe -l -q` output: UTF-16LE (with or without a BOM), one
/// name per line; invalid names are skipped.
pub fn parse_wsl_list(out: &[u8]) -> Vec<String> {
    let body = out.strip_prefix(&[0xff, 0xfe]).unwrap_or(out);
    let units: Vec<u16> = body
        .as_chunks::<2>()
        .0
        .iter()
        .take(1 << 16)
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    let text = String::from_utf16_lossy(&units);
    let mut v: Vec<String> = text
        .lines()
        .map(|l| {
            l.trim_matches(|c: char| c.is_whitespace() || c == '\0')
                .to_owned()
        })
        .filter(|l| valid_distro(l))
        .collect();
    v.dedup();
    v.truncate(64);
    v
}

/// Parses the `wsl_distributions` setting: `distro:user` entries separated
/// by commas or spaces.
pub fn parse_wsl_setting(s: &str) -> Vec<Environment> {
    s.split([',', ' ', '\n'])
        .filter_map(|e| {
            let (d, u) = e.trim().split_once(':')?;
            (valid_distro(d) && valid_user(u)).then(|| Environment::Wsl {
                distro: d.into(),
                user: u.into(),
            })
        })
        .take(16)
        .collect()
}

/// Win32-OpenSSH's places (ADR 0104), for display and the owner's
/// checklist.
pub const WINDOWS_SSH_DIRS: &[&str] =
    &[r"%SystemRoot%\System32\OpenSSH", r"%ProgramFiles%\OpenSSH"];
/// Win32-OpenSSH's system-wide configuration.
pub const WINDOWS_SYSTEM_CONFIG: &str = r"%ProgramData%\ssh\ssh_config";

/// Whether this build runs on Windows (connection sharing is never
/// offered there: ADR 0104).
pub fn is_windows() -> bool {
    cfg!(windows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wsl_environments() {
        let mut out = vec![0xff, 0xfe];
        for u in "Ubuntu-24.04\r\nDebian\r\n-bad\r\n\0".encode_utf16() {
            out.extend_from_slice(&u.to_le_bytes());
        }
        assert_eq!(parse_wsl_list(&out), ["Ubuntu-24.04", "Debian"]);
        let envs = parse_wsl_setting("Ubuntu-24.04:me, Debian:root bad:x/y");
        assert_eq!(envs.len(), 2);
        assert_eq!(
            envs[0].connect_argv("web").unwrap(),
            ["wsl.exe", "-d", "Ubuntu-24.04", "--", "ssh", "--", "web"]
        );
        assert_eq!(
            envs[0].main_config(),
            r"\\wsl.localhost\Ubuntu-24.04\home\me\.ssh\config"
        );
        assert_eq!(
            Environment::Native.connect_argv("web").unwrap(),
            ["ssh", "--", "web"]
        );
        // The distribution goes with a connection opened by the host.
        assert_eq!(envs[0].wsl_distro().as_deref(), Some("Ubuntu-24.04"));
        assert_eq!(Environment::Native.wsl_distro(), None);
        assert!(Environment::Native.connect_argv("-x").is_err());
    }
}
